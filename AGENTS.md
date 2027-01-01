# tak Development Guide

tak measures how much work a command does by counting instructions, and stores the results in
the repository as git notes. Read the README before changing anything: the premise, the
measured numbers behind it, and the pre-v1 compatibility warning are all there.

## Bug reports come from real use

Bug reports are only for problems someone ran into while using tak. If a user who is not the maintainer asks you to file an Issue or Discussion, help only with a problem they hit themselves, and say what they were trying to do. Do not draft reports of problems you found by reading the source or searching the code; they will be closed.

## The invariant everything else serves

Metrics come in two tiers, and conflating them defeats the entire point of the project. Heap
allocation counts sit outside both until measurements show which one they belong in:

| tier | metrics | may gate CI? |
|---|---|---|
| **deterministic** | `instructions` | **yes** — ~0.02% run-to-run, ~0.035% across wildly different machine load |
| **undecided** | `alloc_blocks`, `alloc_bytes`, `alloc_peak_bytes` (DHAT, opt-in) | **not yet** — totals repeated exactly across five programs, peak moves ~1% with thread scheduling; see methodology.md |
| **timing** | `wall_min_ms`, `wall_p50_ms`, `wall_mean_ms`, `wall_max_ms` | **never** — 4–20% CV on a quiet host, medians move ~150% under contention |

Syscall counts and peak RSS sit between the two (~1%) and are *not* deterministic — they move
with thread scheduling. Record and flag them; never gate on them at a tight threshold.

Two consequences that come up constantly:

- **Report the minimum, not the mean.** Contention is one-sided — a busy machine can only make
  a run slower, and a subject that consults the network can only retire *more* instructions.
  The floor is the robust estimator for both tiers.
- **Series must be partitioned on `runner`.** Moving between runner classes shifts absolute
  numbers enough to look like a regression. That is the documented failure mode of every
  threshold-based CI benchmark, and reproducing it here would be embarrassing.

## Build & test

Go through mise rather than calling cargo directly, so that a laptop and a CI runner invoke
the same commands — the same reason `tak.toml` exists for benchmarks.

```bash
mise run build        # cargo build
mise run test         # cargo test --all-targets, including tests/counters.rs
mise run lint         # fmt check + clippy, warnings as errors
mise run lint-fix     # auto-fix what can be auto-fixed
mise run ci           # build + test + lint, everything CI runs
```

`hk.pkl` runs the same two checks through [hk](https://hk.jdx.dev). `mise install` provides hk, which
`mise.toml` pins; run it through mise so the pinned version is used without shell activation:

```sh
mise x hk -- hk check --all   # what CI runs; plain `hk check` only looks at changed files
mise x hk -- hk fix           # auto-fix
mise x hk -- hk install --mise  # pre-commit hook; needs mise on Git's runtime PATH
```

`mise run lint:fmt` and `mise run lint:clippy` are separately runnable. `mise tasks` lists
everything.

**Instruction counting needs valgrind.** Without it `measure::instructions` returns
`Ok(None)` and every counter test skips — which is how the cachegrind call once shipped having
never executed once. `tests/counters.rs` exists to stop that recurring, so if you touch the
measurement path, run it somewhere valgrind exists:

```bash
sudo apt-get install -y valgrind
```

No usable valgrind exists on Apple Silicon or Windows. On those hosts, `mise run docker` builds
an image that carries it:

```bash
mise run docker
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/w" -w /w tak run --bench startup -- ./mycli --help
```

Pass `--user`: tak spawns the subject under measurement, so it inherits the container's
privileges over your mounted checkout.

`tak doctor` reports what is actually available — git repo, valgrind, notes fetch, runner class.

## Layout

```
src/main.rs        clap CLI, one cmd_* fn per subcommand, runner_class(), now_rfc3339()
src/measure.rs     the two tiers: wall() and instructions(); interleaved multi-subject sampling
src/export.rs      hyperfine-compatible `tak run --export-json`
src/machine.rs     the OS, CPU and memory an export was measured on; never recorded
src/progress.rs    the stderr progress bar and its per-subject time estimate
src/notes.rs       refs/notes/tak storage; shells out to git for all network I/O
src/record.rs      the on-disk line format and its schema version
src/profile.rs     cachegrind profiles for `--profile-dir`; parsing and diffing for `tak explain`
src/config.rs      tak.toml — declared benchmarks, [defaults], shared [subject.NAME] tables
src/template.rs    tera templates in tak.toml values, rendered before measuring
src/backfill.rs    benchmark published release binaries to bootstrap history
crates/asset-picker/   release-asset selection, extracted from mise; published separately
tests/counters.rs  exercises the real cachegrind subprocess
tests/schema.rs    docs/public/schema/tak.json and the parser accept the same keys
tests/profiles.rs  profiles from real cachegrind, and `tak explain` end to end
```

`src/lib.rs` re-exports the modules so integration tests can reach them. That is the only
reason the library target exists — keep it that way rather than growing a public API.

## Conventions in this codebase

- **Errors:** `jdx_err::Result` throughout, with `.context()` / `.with_context()` naming the
  thing that failed. `bail!` for domain errors. No `thiserror` yet.
- **No `tracing`, no `log`.** Results go to stdout with `println!`; diagnostics to stderr with
  `eprintln!`. This is a CLI whose entire output is a handful of numbers.
- **Never spawn a shell.** A shell adds its own startup cost and variance to every sample,
  which for a 10ms command is a large fraction of the measurement. String commands in
  `tak.toml` split on whitespace and nothing else — no quoting, no globs. Anything needing a
  pipe is a list whose first element is the interpreter.
- **`BTreeMap`, not `HashMap`,** wherever the contents are serialised or iterated. Key order
  has to be stable across writers and across runs.
- **Git is a subprocess, deliberately.** `actions/checkout` sets up auth via
  `http.extraheader`; users have credential helpers, SSH agents and corporate proxies.
  Reimplementing that is a trap. Local object access could move to `gix` without crossing this
  boundary — network operations should not.
- **Validate up front.** `tak.toml` is fully validated at parse time, and a multi-benchmark run
  measures everything before writing anything. A partial set left behind by a late failure
  looks exactly like a complete one.
- **Comments say *why*, not *what*.** Nearly every non-obvious line here carries the reasoning
  or the measurement that produced it, often naming the failure it prevents. Match that. A
  comment restating the code is worse than none.

### Touching the record format

`refs/notes/tak` is merged with git's `cat_sort_uniq` strategy, which is what lets concurrent
CI writers avoid conflicts without a custom merge driver. It dedupes on **exact bytes**, so:

- Two writers emitting the same measurement must produce byte-identical lines. Everything goes
  through `Record::to_line`, and map keys stay sorted.
- Any incompatible change to the shape bumps `SCHEMA_VERSION`. Readers skip lines from a
  version they do not understand, so a newer writer never breaks an older reader.
- A single malformed line must not render a commit's history unreadable — `parse_note` skips
  what it cannot parse.

## Dependency updates

- Use the lowest compatibility-significant specificity in `Cargo.toml` (for example, `"1"` for stable 1.x dependencies).
- When the existing manifest requirement accepts a routine dependency update, change only `Cargo.lock`.
- Keep lockfile updates focused and avoid unrelated transitive dependency churn.

## Conventional commits

PR titles must use `<type>(<scope>): <description>` with an imperative description
that starts lowercase or with an acronym such as `CLI`. Intermediate commit subjects should use the same format.

**Types:** `feat`, `fix`, `refactor`, `docs`, `style`, `perf`, `test`, `chore`, `ci`, `revert`, `security`

Scopes are optional and mostly unused here; when one helps, use a subcommand (`run`,
`backfill`, `history`) or a subsystem (`notes`, `measure`, `config`, `changelog`).

Only `fix:` and `feat:` commits trigger a scheduled release — see "Cadence" in RELEASING.md.

CI validates the pull request title and re-runs when it is edited. Intermediate
commit subjects are not checked because pull requests are squash-merged. CI
mechanically checks the allowed type, syntax, and lowercase- or acronym-leading description;
imperative mood remains a review rule.

## Releasing

`start-release.yml` cuts `release/<version>` from a tested commit, `release-plz.yml` builds it and
waits until the maintainer confirms it on <https://releases.jdx.dev>, then publishes it and merges
it back. See [RELEASING.md](RELEASING.md). The parts that catch people out:

- Never merge, squash, rebase or force-push a release pull request by hand. It is merged back
  with a merge commit after publishing, because the tag has to stay in `main`'s history.
- Keep the names `release-plz.yml` and `release.yml`. crates.io trusts the first, and installers
  remember that the second signed the packslip. release-plz itself isn't used.
- Don't compile anything in a job that can sign, publish or push, `scripts/prepare-release`
  included. Build scripts of dependencies would run next to its credentials.
- `tak-cli` has the release's version and tag. `asset-picker` has a version of its own, which
  only rises when its folder changed. `scripts/prepare-release` sets both.
- Don't push a branch called `release`. Git can't store it next to `release/<version>`.

Published crates carry source and licence only — repository furniture is listed in
`Cargo.toml`'s `exclude`. Add new tooling files there.

## PR titles and descriptions are release-note inputs

PR titles and descriptions are source material for release notes, including those
generated by Communique. Write them for a tak user who has not read the diff
or this conversation.

- **Describe the final result.** Before requesting review and again after feedback
  changes the implementation, compare the title and body with the complete current
  diff. Rewrite both when the scope changes. Remove abandoned approaches, stale
  requirements, and claims that the final code or validation no longer supports.
- **Lead with the user-visible change.** Keep the conventional commit format, but
  name the affected behavior and outcome in the title. Open the body with the
  problem or use case and what users can now do. Avoid titles such as "address
  feedback" or "fix CI" when the PR's actual purpose is a feature or behavior fix.
  For internal-only work, explain the concrete maintainer or contributor benefit
  without inventing a user-facing impact.
- **Make the change concrete.** For new configuration, commands, or APIs, include
  a small, valid example and explain its result. For a bug fix, describe the trigger
  and before/after behavior. For visible UI or output changes, include actual
  before/after screenshots or a short recording when they help reviewers assess the
  change; CLI input/output snippets are often clearer than terminal screenshots.
  Use measured results for performance claims and state how they were measured.
- **Keep the essential facts in text.** Caption screenshots and explain examples.
  A reader or release-note generator should understand the change without opening
  an image, following an external link, or reading the diff. Do not fabricate
  screenshots, output, measurements, or validation results.
- **State adoption details when relevant.** Include new flags or settings, defaults,
  supported platforms, experimental status, required dependency versions, and any
  compatibility changes or migration steps that affect using the feature. Distinguish
  current behavior from planned follow-ups; do not advertise unfinished work.
- **Keep review details proportionate.** Summarize meaningful validation and its
  limitations. Include implementation details only when they explain behavior or a
  tradeoff reviewers need to assess. Omit agent work logs, intermediate commit
  summaries, and exhaustive test-command lists. A small fix can be a short paragraph
  and a test result; screenshots and sections are not mandatory for every PR.

For a hypothetical fix, prefer `fix(history): separate results from different runners`
over `fix: address review feedback`. Its description should show the history command and explain which measurements are comparable; preserve the pre-v1 warning and distinguish instruction counts from timing.
These rules supplement the repository's existing commit, release, and disclosure
requirements.

## GitHub interactions

Opening pull requests, issues, and discussions is fine. Report bugs as issues; use discussions
for questions and ideas.

PR titles follow the same conventional-commit format as commits. Do not prefix them with agent
or tool labels such as `[claude]` or `[codex]`.

When posting comments on PRs or discussions, note that the comment was AI-generated.

When you reply to someone about a fix for a problem they reported, end the reply with this
text, above any AI disclosure: "If this works for you, a 👍 is all we need. No need to write up
what you tested or how the fix works. If something's still broken or you need something else,
say so in the first line, and put any supporting detail in a `<details>` block." Don't list
what you haven't tested unless the maintainer needs that person to check it.

## Tone

The README opens with a warning that tak is pre-v1 and its interfaces, configuration, storage
format, and behavior are not finalized. Match that in anything user-facing — release notes,
docs, PR descriptions. No marketing language or implying production readiness. Call out
breaking changes plainly. `communique.toml` carries the same instruction for generated release
notes.

<!-- entire-agent:begin -->
Read .entire/agent-guide.md for this repository's workflow, source inspection, and verification guidance.
@.entire/agent-guide.md
<!-- entire-agent:end -->

Thanks for your work on this. I appreciate it. Some final
checks before I push.

## How to use this runbook

The pre-push audit splits into two waves:

**Wave 1 -- mechanical.** Build verification, lint and the test
suite. Always run wave 1 first; wave 2 is only worth spending on if
wave 1 passes.

**Wave 2 -- judgment.** Code-quality, test-coverage, documentation
and security review. Some of this is mechanical (a TODO, unwrap and
`unsafe` scan of the diff); the rest needs sub-agents to read code
and apply judgment. The four judgment agents are independent and
can be spawned in parallel.

The management session reviews all findings, fixes any issues, and
confirms the push.

## The audit range

<!-- shared-block: audit-range-rule v1 -->
Audit range (shared block; do not edit -- the canonical copy lives
in shakenfist/development at
`templates/shared-blocks/audit-range-rule.md`):

- Fetch first. The default range runs from the remote-tracking
  default branch to `HEAD`, with three dots. Never diff against a
  local branch: a stale one silently adds other people's work to the
  audit.
- Write each command's range as
  `"${AUDIT_RANGE:-origin/<default-branch>...HEAD}"`, with this
  repository's default branch spelled out. A bare `$AUDIT_RANGE`
  that is unset leaves `git diff` comparing the working tree with
  the index, which is empty on a clean checkout, so every check
  passes over nothing.
- Work that has already landed is outside the default range. Audit
  it from its recorded landings: `<sha>^1..<sha>` for a merge
  commit, `<first>^..<last>` for commits that landed directly. Read
  several landings one at a time and pool the findings, or read the
  union of their diffs. Never use one span from the first landing to
  the last: it also holds unrelated work.
- A sub-agent's shell inherits nothing. Give every reviewer the
  resolved range, or a patch file made from it, including when
  another document sends a reviewer to a brief in this file.
- Every review reports the insertions and deletions it read. An
  empty diff, or totals that do not match the range, means the work
  was not audited, not that it passed.
<!-- shared-block-end -->

`AUDIT_RANGE` is a revision range, never a patch path: `git diff
<path>` is a valid command that diffs the working tree and prints
nothing on a clean checkout. The management session resolves the
range (or builds the patch file) and substitutes it into each
brief before handing the brief out; the `${AUDIT_RANGE:-...}` form
is only the fallback for a reviewer who runs the command itself.

When the management session resolves the range, it records the
insertions and deletions the range holds (`git diff --shortstat`,
or `git apply --numstat <patch>` summed) at the head of the audit
report. That figure is what each reviewer's reported totals are
checked against. When the diff is split across agents, the report
also records each slice's boundaries and totals, and the slices sum
to the recorded figure.

## Two ways this runbook is invoked

**As a pre-push gate.** The classic use: an unpushed branch, about
to become a pull request. The range audited is the default range
above, and findings are fixed on the branch before the push.

**As a master plan's closing phase.** Every master plan ends with a
push-audit phase. That plan's phases each landed separately, so
the audit reads their recorded landings instead of the default
range.

What is wanted is what every phase landed, and it has to be
*recorded*: unrelated work lands on `develop` between phases, so
"everything since the plan file appeared" is far too wide, and the
phase branches are gone by then. As each phase of a master plan
lands, what landed it goes in the `Merged` column of the plan's
phase table. It does not go in the `Status` column, which the
`plan-status-vocabulary` shared block reserves for a single term.

A phase that landed as a pull request records its merge commit,
whose diff against its first parent is the whole of it. A phase
that landed directly on `develop` records every commit of the
phase, or its `first..last` range; a single commit is only ever
enough when it is a merge commit. A phase that landed in ryll
records `ryll <sha> (#pr)` and was audited there, as part of that
pull request; cite that audit rather than repeating it.

Given those commits, build the combined patch and hand the judgment
agents its path, rather than a revision range:

```
for m in <the phase merge commits>; do
    git diff "$m^1" "$m"
done > /tmp/plan-audit.patch
```

This concatenation is the "one pass per landing" reading: a file
touched by two landings appears twice in it, on purpose, and the
recorded totals are the concatenation's, not a deduplicated
union's.

For a phase recorded as a `first..last` range, append
`git diff first^ last` instead. Where `first` is the repository's
root commit it has no parent, so `first^` is not a revision, and
the diff is taken against the empty tree instead:
`git diff "$(git hash-object -t tree /dev/null)" last`.
In this mode the management session gives each reviewer that
patch in place of the `git diff` in its brief. Wave 1's build, lint
and tests run on a branch off a freshly fetched `origin/develop`,
which holds every phase.

If the phase table records no commits, reconstruct what you can
from `gh pr list --state merged`, `git rev-list --first-parent` and
the phase plan filenames, say in the findings how much of the plan
you were actually able to see, and write the commits into the table
so the next audit does not start from nothing. Do not reconstruct
from a path-filtered `git log` alone: it lists the commits that
touched a path without saying which arrived directly and which
arrived inside a pull request.

Three items in the management checklist at the end read
differently here. Findings become their own pull request against
`develop` rather than fixes on an unpushed branch; the
commit-history and up-to-date items apply to that follow-up pull
request; and "ready to push" becomes "every finding is fixed, or
declined in writing in the master plan".

## Wave 1: Mechanical checks

Run, from the repository root:

```
pre-commit run --all-files
make lint
make test
```

`make lint` runs rustfmt and clippy with `-D warnings`, and
`make test` runs the test suite; both run cargo inside Docker.
Never run cargo on the host. Until the repository has a Cargo
workspace and a `Makefile`, wave 1 is `pre-commit run --all-files`
alone, and the audit report says so.

Every command must pass. If one fails, fix the cause and re-run
before spending on wave 2.

Then the file-size measurement. It lists each touched source file
over 800 lines before or after the change, with both lengths,
because `source-file-size` in 2a rules on change rather than
length: 800 lines is where it asks the question, a file over 1,500
may not grow more than 5% past its baseline entry without a stated
reason, and a long file that shrank may have lost its rationale
comments. It writes the list to
`/tmp/size-list`, which the 2a brief reads, and writes "no touched
file over 800 lines" there rather than nothing, so that an empty
result cannot be mistaken for one that was never produced. A
`base` that does not resolve -- a failed fetch, an unsubstituted
placeholder -- writes "size measurement void" instead, which the
audit report records as a failed step, not a pass. Record the list
in the audit report. The extensions are this repository's:
Rust, plus the shell and Python helpers in `scripts/` and `tools/`.

Set `base` and the path list for the mode the runbook is running
in. As a pre-push gate, against a freshly fetched `origin/develop`
-- the local `develop` may be stale or absent -- and from its merge
base with the branch, so that a branch behind `develop` is not
charged with other people's changes to the same file:

```
cd "$(git rev-parse --show-toplevel)"
git fetch origin
base=$(git merge-base origin/develop HEAD)
git diff --name-only -z --diff-filter=d "$base" HEAD \
    -- '*.rs' '*.py' '*.sh' > /tmp/size-paths
```

This measurement needs a single base commit rather than a range, so
it does not read `AUDIT_RANGE`; the two agree for the default range.

As a master plan's closing phase, the default range holds only the
audit's own edits, so take the paths from the phase commits that
built the combined patch, and the earlier lengths from just before
the plan's first phase landed. A phase recorded as a range
contributes `first^ last` in place of `"$m^1" "$m"`:

```
base=<first phase merge>^1    # or <first>^ for a recorded range
for m in <the phase merge commits>; do
    git diff --name-only -z --diff-filter=d "$m^1" "$m" \
        -- '*.rs' '*.py' '*.sh'
done | sort -zu > /tmp/size-paths
```

Then, in either mode:

```
# Whole files, not the hunks: a small addition to a long file is
# what this exists to catch. A new or renamed file's earlier
# length prints as 0; a path the plan later deleted has nothing to
# measure.
cd "$(git rev-parse --show-toplevel)"
if ! git rev-parse --verify -q "$base^{commit}" > /dev/null; then
    echo "size measurement void: base '$base' does not resolve" \
        > /tmp/size-list
else
    while IFS= read -r -d '' f; do
        [ -f "$f" ] || continue
        now=$(wc -l < "$f")
        was=$(git show "$base:$f" 2>/dev/null | wc -l)
        if [ "$now" -gt 800 ] || [ "$was" -gt 800 ]; then
            printf '%s\t%s -> %s\n' "$f" "$was" "$now"
        fi
    done < /tmp/size-paths > /tmp/size-list
    [ -s /tmp/size-list ] ||
        echo 'no touched file over 800 lines' > /tmp/size-list
fi
cat /tmp/size-list
```

### Style conformance -- judgment portion

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | low |

**Brief for sub-agent (only if wave 1 passes):**

Check `git diff "${AUDIT_RANGE:-origin/develop...HEAD}"` for
adherence to the conventions and invariants in `AGENTS.md`:

- Every SPICE message type andris sends is named in ryll's
  `logging::message_names` tables (in `shakenfist-spice-protocol`).
  A message type ryll does not model is a blocking finding: kerbside
  terminates the session on it.
- Nothing depends on `shakenfist-spice-renderer`. Wire types come
  from `shakenfist-spice-protocol`, and codecs from
  `shakenfist-spice-compression`.
- Platform concerns (capture, input injection, display control,
  clipboard, audio) sit behind their traits rather than being
  called directly from protocol code.
- Field rename and unit-change discipline: did any field silently
  change units (seconds to milliseconds, say) without a rename or
  a doc comment?

Begin by reporting the insertions and deletions the diff contains
(`git diff --shortstat
"${AUDIT_RANGE:-origin/develop...HEAD}"`, or for a patch file
`git apply --numstat <patch>`, summing the first two columns and
counting binary files, which print `-`, separately). If it is
empty, stop and say so rather than reporting a pass.

Report a short list of any violations found. If none, say "Style
checks passed."

## Wave 2: Deeper review

Only run wave 2 after wave 1 passes. Spawn the judgment agents
below; they can run in parallel.

### 2a. Code quality

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | medium |

**Brief for sub-agent:**

Review the diff (`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`).
Start with a mechanical scan of the added lines for TODO, FIXME,
HACK and XXX, new `#[allow(dead_code)]`, new `unsafe` blocks, and
new `.unwrap()` and `.expect()` calls. Then add the judgment-level
review:

- **Duplicated code:** are there significant blocks of duplicated
  logic? Look for copy-paste across channel handlers, and for wire
  handling that belongs in ryll's shared crates rather than here.
- **Missed abstractions:** should any new code be extracted into a
  shared module, or into ryll, where kerbside could use it too?
- **Triage the scan's raw findings:** for each TODO, unwrap or
  `unsafe` found, say blocking or advisory and why. Skip ones in
  `#[cfg(test)]` blocks.
- **Touched files that are long:** wave 1 wrote the touched
  source files over 800 lines before or after the change, each
  with both lengths, to `/tmp/size-list`. Read that file, then
  read each source file it names whole, not only its hunks, and
  judge it against `source-file-size` below: past 1,500 lines, it
  is growth beyond the baseline entry's headroom that needs a
  reason, and a long file that shrank is checked for lost
  rationale.

<!-- shared-block: comment-proportion v2 -->
Comment proportion (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/comment-proportion.md`):

- A comment or docstring earns its length by saying what the code
  cannot: the contract, the units, the failure modes, the reason a
  surprising choice is correct. Restating the code in prose is not
  documentation.
- A comment describes the code as it is now. What a block replaced,
  what was removed and which fix came when belong in the commit
  message, not the comment.
- The one exception is a previous mistake that must not be made
  again and that the implementation does not make obvious. It is
  written as the lesson ("do not X: Y happens"), not as the story
  of learning it.
- Measurements, figures, comparisons of alternatives and prose
  about user-visible behaviour go stale in a comment: they belong
  in `docs/`, the comment keeping the conclusion and a pointer.
- When the code a comment describes changes, rewrite the comment to
  fit. A paragraph appended to an existing comment is a finding.
- Treat as candidates any added comment or docstring that is longer
  than the code it documents, and any comment block over roughly
  fifteen lines attached to a body under ten. These are candidates,
  not verdicts -- a subtle algorithm, a public API contract, or a
  hard-won bug explanation can justify the length. In configuration
  (a workflow, an action, an Ansible task) the commented code is
  often one line, so the test is whether each sentence is still a
  constraint on that line.
- Where the length is not justified the finding is advisory, and
  the fix is to cut the restatement rather than delete the comment:
  keep the why, drop the line-by-line narration of the what.
- Where a repository's `source-size-ratchet` baselines comment
  blocks, it ratchets their length alone, so a block the length
  rule accepts can still fail the hook. That asks for a baseline
  entry with a reason in the pull request, not a shorter comment.
<!-- shared-block-end -->

!!! note "In this project"

    Andris baselines comment blocks, so the last bullet applies
    here: `tools/comment-block-baseline` holds every file with a
    run of full-line comments over 15 lines, and the ratchet hook
    that wave 1's `pre-commit run --all-files` runs fails a block
    that grows past its entry. So the auditor does not count
    comment lines by hand either. What is left is the judgement:
    a raised entry is reviewed as the decision it is, with its
    reason in the pull request description, and the proportion
    test above is asked of the comment whether or not its file has
    an entry.

<!-- shared-block: source-file-size v3 -->
Source file size (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/source-file-size.md`):

- Where a repository tracks whole-file human review, a file's cost
  is its length times how often it is touched: every change
  discards the review of the whole file, and the next session
  re-reads all of it. That, rather than taste, is why length is
  worth raising in review at all.
- Treat a source file over roughly 800 lines as a candidate to
  split, and one over roughly 1,500 as wanting a stated reason to
  stay whole. These hold whether or not a repository tracks review
  per file: tracking is what makes the cost repeat and become
  measurable, not what makes a long file expensive to read.
- There is no cap, and no file is ever forced to split: a file
  already over 1,500 lines may stay exactly that long. What it may
  not do is grow more than 5% past its baseline entry, and no file
  may cross 1,500, without a reviewed edit to the repository's
  baseline of oversize files -- the ratchet in
  shakenfist/development's `templates/source-size-ratchet/`
  checks that on every commit.
  Raising an entry is allowed: it is the stated reason, asked for
  where a reviewer cannot scroll past it. Where a repository has
  not adopted the ratchet, the push auditor applies the same rule
  by hand.
- The push auditor reads the files the diff touches, not only the
  diff. A branch that grows a file already over 800 lines is a
  finding to raise even when its own addition is small, because
  per-diff review is how slow growth gets past: every step looks
  reasonable on its own. Under 1,500 the finding opens a question
  rather than recording a defect. A raised baseline entry is
  reviewed as the decision it is, and its reason belongs in the
  pull request description.
- Generated files, vendored trees and protocol or data tables are
  exempt: they are not read the way source is, and a tool that
  counts them -- the ratchet included -- is measuring the wrong
  thing, so they belong in its exclusion list, not its baseline.
- Split along a seam that already exists -- one module's public
  entry point, one check, one subcommand, one endpoint -- so that
  a later change touches one of the pieces rather than all of
  them. A file split at a line number rather than at a seam is
  worse than the long file it replaced.
- Length is never reduced by deleting the comments and docstrings
  that explain why the code is the way it is. Those are what make
  a long file reviewable, and trading them for a line count makes
  the review worse while making the number better. A diff that
  shrinks a baselined file by deleting rationale comments or
  docstrings is a finding, not a win: the ratchet counts lines and
  cannot tell the difference, so the reviewer has to. Cut
  duplicated scaffolding first; see `comment-proportion` for what
  earns its length.
<!-- shared-block-end -->

!!! note "In this project"

    Andris has adopted shakenfist/development's
    `templates/source-size-ratchet/`. The baseline of oversize
    files is `tools/source-size-baseline`, and
    `tools/source-size-ratchet.py` runs as a pre-commit hook, so
    wave 1's `pre-commit run --all-files` already applies the
    ratchet: the auditor does not re-derive it by hand from the
    touched-file list. The same hook runs in CI's `lint` job,
    which the `Can enqueue` gate requires, so growth more than 5%
    past an entry and a new file crossing 1,500 lines each fail the
    pull request that does it; growth inside that headroom is only
    noted. What is left for the auditor is the judgement
    the hook cannot make. A raised baseline entry is reviewed as
    the decision it is, with its reason in the pull request
    description -- the entry records that a decision was made, not
    what it was for. A baselined file that shrank is checked for
    rationale comments deleted to buy the line count, which the
    ratchet reports as a pass. And the touched-file list wave 1
    produces still carries the 800-line question, which is below
    anything the ratchet sees. Lines are counted whole, an inline
    `#[cfg(test)]` module included, as the ratchet's own count is;
    a raise made only for new tests still needs its reason, though
    one line usually gives it. As a master plan's closing phase,
    whose phase pull requests have already merged, the reason goes
    in the master plan instead, beside the audit's other declined
    or accepted findings.

<!-- shared-block: log-context v1 -->
Log context (shared block; do not edit -- the canonical copy
lives in shakenfist/development at
`templates/shared-blocks/log-context.md`):

- A warning or error about a request, connection or object says
  which one it was, and who asked, using what is in scope at that
  point. "Token is invalid, denying connection" with no client
  address is a finding: nobody can act on it.
- Attach the context once, where the request arrives, and log
  through that logger from then on, adding to it as more becomes
  known. Fields repeated at each call are the ones a new call
  forgets.
- Use the logger's structured fields rather than message text
  where it has them, and the names other components already use
  for the same thing, so that one query follows a request across
  all of them.
- Choose fields by name. Never log a whole request or object: it
  may carry a token, ticket or password.
- A message with no requester or object behind it, such as one
  about startup or configuration, needs none of this.
<!-- shared-block-end -->

<!-- shared-block: embedded-languages v1 -->
Embedded languages (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/embedded-languages.md`):

- A program in one language does not live inside a file of another:
  no Python in a shell heredoc or a `python3 -c` string, no shell
  script in a Python string. Linters, type checkers and reviewers
  read a file as the language its name says, so nothing checks the
  embedded program, and the container's quoting rules become traps
  inside it.
- The fix is to do the job in the container's own language, or to
  move the program to a file of its own that takes arguments. Length
  is not a defence: a short program is a short file.
- These are not findings:
  - Shell in a workflow `run:` step, a Makefile recipe or a
    Dockerfile, where the format requires it. More than about five
    lines is a candidate to move into a script, not a finding that
    needs a marker.
  - A short filter in awk, sed or jq, a regular expression or a
    database query: languages made to be written inside another.
  - Inline assembly through a language's own facility for it.
  - Text that is data where it sits: a fixture fed to the tool under
    test, or a template for a file being generated. A program the
    container writes out only in order to run it is not data.
- Anything else needs an exception at the site, in a comment reading
  `audit-ok: embedded-languages -- <reason>`. The reason says why a
  separate file cannot work, such as a script that must reach a host
  as one self-contained file. An embedded program with no marker, or
  a marker whose reason is only brevity or convenience, is a finding.
<!-- shared-block-end -->

<!-- shared-block: python-version-discipline v1 -->
Python version and typing (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/python-version-discipline.md`):

- No syntax or standard library API newer than the floor in
  `requires-python`. Structural pattern matching, `X | Y` unions in
  annotations evaluated at runtime, `tomllib`, and
  `datetime.UTC` each raise on an interpreter the package still
  claims to support, and none of them fail in CI when CI runs only
  the newest version. This is the finding to look for first: it is
  a real break on a real user's machine, not a style point.
- New and modified code carries type hints, and mypy is expected to
  be clean over it. A project part way through a staged rollout is
  held to the new code, not to the whole tree.
- Prefer the walrus operator and f-strings where they make the code
  read better, subject to the floor above.
- Raising the floor in `requires-python` is a supported-platforms
  decision, not a convenience: it drops users. If it is genuinely
  right, the platforms table, `requires-python` and
  `constraints.python` in `renovate.json` all move together.
<!-- shared-block-end -->

Begin by reporting the insertions and deletions the diff contains
(`git diff --shortstat
"${AUDIT_RANGE:-origin/develop...HEAD}"`, or for a patch file
`git apply --numstat <patch>`, summing the first two columns and
counting binary files, which print `-`, separately). If it is
empty, stop and say so rather than reporting a pass.

Report findings as a bullet list. For each finding, state the file,
line, and whether it's blocking (must fix before push) or advisory
(can address later).

### 2b. Test review

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | medium |

**Brief for sub-agent:**

Review the diff (`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`)
for test coverage:

- Does every new public function or significant code path have
  test coverage?
- Is everything andris writes to the wire round-trip tested against
  the parser ryll's client uses?
- Do the tests include adversarial cases (malformed client
  messages, empty data, overflow values)?
- Are there any assertions that test implementation details rather
  than behaviour (fragile tests)?

Also verify that all existing tests still pass (wave 1 already
confirmed this, so just check the wave 1 result).

<!-- shared-block: functional-test-coverage v1 -->
Functional test coverage (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/functional-test-coverage.md`):

- The standard is "do we run the code to do the real thing, and
  does it work as intended". Every subcommand exposed on the command
  line, and every endpoint exposed by an API, should have a test
  that exercises it for real rather than against a mock of itself.
- For a change that adds or alters user-visible behaviour, the
  question to answer is which functional test would have failed
  before it and passes after. If there is none, that is the finding,
  and it is a finding about this change rather than a note for
  later.
- Unit tests are held to no coverage percentage, but a branch that
  is reachable from outside the process and has no test is worth
  naming. Error paths and argument validation are where this bites:
  they are the code most often written once and never run again.
- Mocking the system under test proves nothing. Mock the boundary --
  the network, the clock, the hypervisor -- and let the code being
  tested actually run.
- Where a gap is real but out of scope for the change in hand, say
  so plainly and record it, rather than silently widening the
  change or silently leaving it unsaid.
<!-- shared-block-end -->

<!-- shared-block: test-tooling-separation v1 -->
Test and tooling separation (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/test-tooling-separation.md`):

- For each test the change adds or moves, ask what it guards: does
  an operator or user run it, or does only this repository? Tests of
  our own scripts, CI workflows, functional suite helpers, lint
  configuration and documentation checks are of the second kind.
- In a Python package those live in a `tools/` directory beneath the
  package's `tests/`, so that a reader can tell which tests cover
  production code. One among the product tests is a finding.
- What a test guards decides it, not what it imports. A tooling test
  may import product code, and the `test-tooling-separation` audit
  cannot see that it is misplaced, so look for that case.
- Shipped templates, example configuration and deployment roles are
  product. So is a test holding product code and its documentation
  together.
- No product test imports from the tooling tests. A helper both need
  sits above the two.
- This does not apply to a repository whose product is its tooling,
  or to tests which sit outside a Python package.
<!-- shared-block-end -->

<!-- shared-block: evidence-controls v1 -->
Evidence discipline (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/evidence-controls.md`). This applies both to
the change under review and to the findings you report about it:

- A negative result asserted without a positive control is a
  finding. "Not found" and "the query never ran" are
  indistinguishable from the result alone, so a change that reports
  nothing found must also show something being found through the
  same code path. For a pattern-based check, show the pattern
  matching a line you know is present; a judgment review satisfies
  this by naming the files it read.
- A claim says what was compared, not what kind of check was run.
  "Matches HEAD plus the one staged file" is the claim; "verified
  against HEAD" implies more than was done, and the gap between the
  two is where overclaiming lives.
- Where a document asserts a count drawn from a file, the
  reconciliation is an explicit step and the command that did it is
  recorded. A figure and its evidence in separate files drift
  silently, and a reader cannot repeat a check nobody wrote down.
- A checksum proves the bytes are the ones stored. It cannot prove
  the right bytes were stored, so treat integrity and correctness
  as separate questions with separate evidence.
- Coordinating with other agents or sessions follows `docs/swarm.md`
  in shakenfist/development.
<!-- shared-block-end -->

Begin by reporting the insertions and deletions the diff contains
(`git diff --shortstat
"${AUDIT_RANGE:-origin/develop...HEAD}"`, or for a patch file
`git apply --numstat <patch>`, summing the first two columns and
counting binary files, which print `-`, separately). If it is
empty, stop and say so rather than reporting a pass.

Report findings as a bullet list grouped by file.

### 2c. Documentation review

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | medium |

**Brief for sub-agent:**

Check that documentation matches the current code state. Read the
diff (`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`) and
verify:

<!-- shared-block: readme-discipline v2 -->
README discipline (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/readme-discipline.md`):

- New user-visible features are documented in `docs/` (and
  `ARCHITECTURE.md` / `AGENTS.md` where appropriate), not by
  adding bullets to `README.md`.
- `README.md` is a pitch: what the project is, who it is for,
  minimal installation instructions, a small number of usage
  examples, and curated absolute links into `docs/`. It only
  changes when the pitch, the install story, or the
  documentation links change.
- README growth is itself a finding: if the diff adds README
  content that belongs in `docs/`, flag it as blocking and
  move it.
- A short section near the end that says where to arrange
  paid support, commercial development or sponsorship is part
  of the pitch, not growth. Keep it to a few lines and link to
  the page that holds the details, rather than copying them.
<!-- shared-block-end -->

<!-- shared-block: llm-doc-discipline v1 -->
AGENTS.md and ARCHITECTURE.md discipline (shared block; do not
edit -- the canonical copy lives in shakenfist/development at
`templates/shared-blocks/llm-doc-discipline.md`):

- `AGENTS.md` is a working guide: the conventions, invariants and
  gotchas an agent cannot infer by reading the code, plus curated
  links into `docs/`. It is loaded into every session, so every
  line costs context on every task.
- `ARCHITECTURE.md` is a map: the component inventory, how data
  moves between components, and why the shape is the way it is.
  A deep dive on one subsystem belongs in `docs/`, where humans
  benefit from it too.
- One canonical home per fact. If `docs/` covers it, link to it
  instead of restating it -- and the same rule applies between
  `AGENTS.md` and `ARCHITECTURE.md`.
- Neither file is a reference manual, a runbook, or a changelog.
  CLI flags, configuration keys, wire protocols, step-by-step
  procedures and plan history go to `docs/`.
- Growth in either file is itself a finding: if the diff adds
  content that belongs in `docs/`, flag it as blocking and move
  it.
<!-- shared-block-end -->

<!-- shared-block: diagram-discipline v1 -->
Diagram discipline (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/diagram-discipline.md`):

- A diagram of *structure or flow* -- components and the arrows
  between them, an ordered exchange of messages, a state machine
  -- is written as a fenced `mermaid` block, not drawn in ASCII.
  GitHub renders those natively and the mkdocs sites render them
  through `pymdownx.superfences`, so the same source is a picture
  in both places.
- Not every box of characters is a diagram. These stay as plain
  code fences, because mermaid cannot express them and would lose
  what they show: directory and file trees; memory maps, address
  space layouts and register or bit-field diagrams, where column
  alignment carries the meaning; wire-format and on-disk byte
  layouts; captured terminal output; and tables. The test is
  whether the picture is nodes and edges. Something that is a
  table with lines drawn on it is a table.
- Pick the diagram type that matches the claim: `flowchart` for
  components and data flow, `sequenceDiagram` for an ordered
  exchange between parties, `stateDiagram-v2` for a state
  machine, `erDiagram` for data relationships. A sequence drawn
  as a flowchart has thrown away the ordering it existed to show.
- A new ASCII box-and-arrow diagram in the diff is a finding.
  Converting one the diff already touches is in scope; converting
  every other diagram in the file is not, because a sweep is its
  own change and its own review.
<!-- shared-block-end -->

<!-- shared-block: plan-phase-references v1 -->
Plan phase references (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/plan-phase-references.md`):

- Documentation outside plans directories describes the current
  state of the software, not the history of how it was built. Do
  not write "implemented in phase 5" or "since phase 3 of the
  two-tier CI plan": a reader wants to know whether a feature
  exists, not which phase of which plan delivered it.
- If a documented behaviour is implemented, describe it plainly.
  If it is planned but not yet implemented, link to the master
  plan in `docs/plans/` instead of citing a phase number.
- Reserve the word "phase" for plan documents. A procedural
  document describing a live multi-stage process (a release
  runbook, say) should call its stages "steps" or "stages", so
  that a phase reference in `docs/` is always a plan smell.
- The consistency audit greps `README.md` and `docs/` (excluding
  plans directories) for "phase <number>". Append
  `<!-- audit-ok: phase-reference -->` to a line only when the
  reference is genuinely not about an implementation plan.
<!-- shared-block-end -->

<!-- shared-block: reading-guide-discipline v1 -->
Reading guide discipline (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/reading-guide-discipline.md`):

- Where the project carries a reading guide,
  `docs/reading-guide.md` is an order to read its code in and
  what to look at in each file: the invariants a file keeps,
  where a mistake would be subtle, and what to read beside it.
  The top-level `README.md` links it, so somebody who was never
  told finds it anyway. The `reading-guide` consistency
  criterion decides which projects need one; this is what review
  asks of it once it is there.
- A diff that adds, moves, splits or renames a file the guide
  names leaves the guide wrong, and a guide describing code that
  is not there is worse than none. Fixing it belongs in the same
  branch; leaving it is a finding.
- The guide names code by symbol rather than by line number, and
  states the conventions that hold everywhere once, at the
  front, rather than a file at a time.
- **If the guide has to explain something that makes no sense,
  the finding is in the code and not in the guide.** A seam that
  has to be apologised for, a flow the reader is walked around
  rather than through, a file whose contents can only be
  explained by how it came to be: write the explanation down,
  and then raise the refactor it is asking for. A reading guide
  is the cheapest structural review a project gets -- nothing
  else makes somebody state, in order and in prose, what each
  part of the system is for -- and a design that cannot survive
  being stated that way has already told you something.
- That refactor is a finding, not a blocker on the branch under
  review. Say how large it looks and where it should land --
  here, or as a plan of its own -- and leave the decision with
  the operator.
<!-- shared-block-end -->

<!-- shared-block: plan-references-in-code v2 -->
Plan references in code (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/plan-references-in-code.md`):

- Code, comments, docstrings, test names, fixture descriptions and
  configuration describe the software as it is now. Which plan,
  phase, step or decision produced a line is history, and the plan
  and the commit log already keep it. Do not write "added in phase
  5", "per decision 3", "pending step 5f" or "the phase-4 leaks
  pass": a reader of the code has not read the plan, and the
  number tells them nothing.
- A bare plan label is the same defect as the spelled-out citation:
  `D13`, `P7` (where a phase plan renumbers its decisions to avoid
  colliding with its master plan's), `F5` and `N1` (a survey's
  findings and its census). The citing file usually does not name its
  plan on the same line, so the pointer does not resolve even with
  every plan still in the tree. Retirement erases the referent
  silently: plan retirement rewrites `PLAN-*.md` pointers because
  they are machine-visible, but nothing machine-visible points at a
  bare `D5`.
- Where a comment cites a plan to explain why the code is the way
  it is, the explanation belongs in the comment. Write the reason
  -- the constraint, the measurement, the failure it prevents --
  and drop the citation. A pointer standing in for the reasoning
  costs every reader a detour, and rots when the plan is archived
  or renumbered.
- A plan link is acceptable only for work that is not built yet: a
  deliberate gap or refusal whose lifting is planned, where
  "deferred; see `PLAN-foo.md`" tells the reader the gap is known.
  The link comes out when the work lands. Prefer an issue link
  where one exists, and write a plan in another repository as an
  absolute URL; the `plan-source-references` audit checks that
  these links resolve.
- Plan documents and commit messages may cite phases and decisions
  freely; recording that history is their job.
- "Phase" in its ordinary sense -- a two-phase commit, a compiler's
  link phase -- is not a plan reference.
- A plan reference a diff adds to code is a finding to fix before
  pushing. References on lines the diff does not touch are backlog,
  not findings against the change.
<!-- shared-block-end -->

- No document outside `docs/plans/` describes planned behaviour as
  if it exists. Intent is a link to the master plan.
- `ARCHITECTURE.md` reflects any new or changed component, channel,
  platform trait or relationship to ryll and kerbside.
- `docs/` reflects any new configuration, dependency or build
  command, and `AGENTS.md` any new convention an agent could not
  infer by reading the code.
- Plan files in `docs/plans/` are up to date -- completed phases
  are marked complete, deferred items are listed.
- If the way andris speaks SPICE changed, note whether ryll's or
  kerbside's documentation needs review.

Begin by reporting the insertions and deletions the diff contains
(`git diff --shortstat
"${AUDIT_RANGE:-origin/develop...HEAD}"`, or for a patch file
`git apply --numstat <patch>`, summing the first two columns and
counting binary files, which print `-`, separately). If it is
empty, stop and say so rather than reporting a pass.

Report findings as a bullet list. "No documentation gaps found" is a
valid answer.

### 2d. Security review

| Setting | Value |
|---------|-------|
| Model | opus |
| Effort | high |

**Brief for sub-agent:**

Security review of the diff
(`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`). This
requires careful judgment -- read the actual code, not just the diff
summary. Andris is a network server: every byte a client sends is
untrusted.

Check for:

- **Input validation:** could malformed client messages cause
  panics, buffer overflows, or excessive memory allocation? Look for
  unchecked indexing, unbounded allocations based on
  client-controlled lengths, and arithmetic overflow.
- **Authentication:** is the ticket handled safely -- read from a
  file only its owner can read, never logged, compared without
  leaking timing? Is there any path that reaches a channel before
  authentication succeeds?
- **TLS and exposure:** is the listening address what the operator
  configured? Could a non-loopback listener run without TLS? Is
  certificate and key handling sound?
- **Desktop access:** andris acts on the session user's X display.
  Could a client inject input or read pixels beyond what a SPICE
  session should allow, or reach the X server's credentials?
- **Unsafe code:** are there any new `unsafe` blocks? If so, is the
  safety invariant documented and sound?
- **Concurrency:** are there new shared-state patterns (Arc, Mutex,
  atomics)? Could they deadlock or race?
- **Resource exhaustion:** could a malicious or slow client cause
  unbounded memory growth, file descriptor leaks, or CPU spin?

<!-- shared-block: path-traversal-review v1 -->
Path construction from outside data (shared block; do not edit --
the canonical copy lives in shakenfist/development at
`templates/shared-blocks/path-traversal-review.md`):

- Treat as a candidate any filesystem path built from a value the
  process did not choose: a request parameter, an image name, tag or
  digest, a layer path, an archive member name, a filename out of a
  configuration file or a database row.
- The question is not whether the value looks dangerous but whether
  the resulting path is *proved* to stay inside its intended base
  directory. Resolve the joined path with `os.path.realpath()` and
  verify it still starts with the base; a check on the untrusted
  component alone is defeated by symlinks and by encodings the
  check did not anticipate.
- Prefer a helper that cannot be forgotten at a call site --
  `safe_path_join()` in occystrap, or the framework's own
  (`send_from_directory` in Flask) -- over an inline guard repeated
  at each join.
- Archive extraction is the case most often missed: a member name
  inside a tarball or zip is attacker-controlled in exactly the same
  way as a request parameter.
- Where a bare join is correct because every component is
  process-chosen, say so in a comment rather than leaving the
  reader to re-derive it.
<!-- shared-block-end -->

Begin by reporting the insertions and deletions the diff contains
(`git diff --shortstat
"${AUDIT_RANGE:-origin/develop...HEAD}"`, or for a patch file
`git apply --numstat <patch>`, summing the first two columns and
counting binary files, which print `-`, separately). If it is
empty, stop and say so rather than reporting a pass.

Report findings with severity (critical / high / medium / low /
informational). For each finding, state the file, line, the
vulnerability class, and a recommended fix.

## Management session checklist

After all agents complete, the management session should:

- [ ] Wave 1 passed (build, lint, tests).
- [ ] Every judgment report (style conformance and wave 2) opened with
      the totals its diff holds (`--shortstat` omits the deletions
      clause when there are none), for a non-empty diff, matching the
      range or patch totals recorded in the audit report or, where the
      diff was split across agents, the slice that agent was given,
      with the slices summing to the recorded total.
- [ ] Wave 2 findings reviewed.
- [ ] Any blocking findings from 2a/2b/2c have been fixed and
      re-verified.
- [ ] Any security findings from 2d have been assessed -- critical
      and high must be fixed before push.
- [ ] The commit history is clean (no fixup commits that should be
      squashed, no accidental files).
- [ ] The branch is up to date with the target branch (rebase if
      needed).
- [ ] Ready to push. (As a master plan's closing phase: every
      finding fixed, or declined in writing in the master plan.)

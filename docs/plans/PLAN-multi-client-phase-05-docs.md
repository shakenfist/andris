# Phase 5: The documentation reversal

Phase 1 already made the eight places that promised one client say
something true, because a default of three left them wrong the
moment it landed. What is left is the part a sweep cannot do. The
rules that govern a shared desktop are stated in four places inside
a manual organised by something else -- the cap and the eviction
under a heading about listeners and TLS, the clipboard's four rules
inside the clipboard section, the fixed size inside the resize
section -- the lock-key rule is stated only in a page about RDP,
and the commitment this plan reverses still stands unreversed in
the plan that made it. This phase gives the rules one home, retires
the commitment, and narrows the claims another repository makes
about SPICE servers in general that andris is now a counter-example
to.

Master plan:
[PLAN-multi-client.md](PLAN-multi-client.md), phase 5 of six.

**Planning effort: medium.** The master plan assigns medium effort
to phases 4 and 5. Nothing here turns on SPICE protocol semantics
or concurrency: no code changes, and the one judgement the phase
carries -- which page owns which fact -- is made in decision 2
rather than left to the implementer.

## Scope

In scope:

* `docs/several-clients.md`: one page stating every rule that
  applies only when more than one client holds the desktop. The
  cap and the eviction, the farewell the evicted client gets, the
  quiet deadline, the fixed desktop size, the clipboard's four
  rules and two limits, the lock keys, and the interleaving of
  input.
* Moving those rules out of `docs/running.md` and `docs/xrdp.md`
  rather than restating them, leaving a pointer at each old site.
* The lock-key rule stated for two SPICE clients, read from the
  code rather than carried over from `xrdp.md`'s RDP framing.
* Retiring the commitment at `PLAN-x11-desktop.md:122`, and the
  Future work entry at `:1019` that this plan has now shipped.
* A consistency sweep over the live documentation, with the
  commands that prove it recorded here and their output in the
  Execution notes.
* Narrowing the seven places in kerbside's documentation that
  state as general to SPICE servers a limit that is now true only
  of the hypervisors kerbside reaches.

Out of scope, and stated here because each is a thing a reader
will expect:

* **Re-doing phase 1's sweep.** The survey checked all eight
  places in the master plan's table against the tree and found
  every one of them already true; see finding 1. What the sweep
  in step 5c checks is that the new page did not reintroduce a
  second statement of a fact, not that phase 1 worked.
* **Rewriting historical phase plans.** Five pre-multi-client
  phase plans in andris and one in kerbside still say andris, or
  a session, serves one client at a time. A phase plan is a
  record of what was true when the phase ran; rewriting it
  falsifies the record. The sweep's scope is the live
  documentation, which decision 8 defines, and plan files are
  excluded from it deliberately.
* **Ryll.** The survey looked, and ryll's own documentation makes
  no claim about how many clients andris serves; what it says
  about a server "where the newest client wins, such as andris"
  is still true. Nothing is owed there. See finding 5.
* **A consistency-audit check for this.** The sweep is a command,
  not a committed script (decision 8). A permanent check belongs
  in `shakenfist/development`'s audit framework if it belongs
  anywhere, which is another repository and another plan; it goes
  to Future work.
* **`AGENTS.md`.** No convention changed. The one line it carries
  about client count is already true.
* **Any change to `andris/src/`.** This phase reads the code in
  step 5a and changes none of it. A step that finds the code and
  the documentation disagree stops and says so rather than
  changing either.

## What the survey found

The survey verified every factual claim in the master plan's phase
5 section, and the claims the previous session's progress note
added to it, against andris at `7b8dce4`, kerbside at `d9100f5`
and ryll at `98741d3b`.

### 1. Phase 1's sweep held, and phases 2 to 4 did not break it

All eight locations in the master plan's table now state the
bounded-N behaviour, fixed by `480309c` ("Say that andris serves
more than one client"). Their line numbers have moved:

| In the table | Today | What it says now |
|---|---|---|
| `PLAN-x11-desktop.md:122` | `:122` | **Still unreversed.** See finding 4 |
| `PLAN-x11-desktop.md:125` | `:125` | Carries the cross-reference, as the section claims |
| `ARCHITECTURE.md` | `:24`, `:26`, `:206-208` | A bounded number of clients, the eviction, and the fixed size |
| `README.md:34` | `:34` | "to a few clients at once" |
| `AGENTS.md:12` | `:11-12` | "to several clients at once" |
| `docs/index.md:13` | `:13-15` | "to several clients at once" |
| `docs/running.md:402-403` | `:539-566` | "up to `--max-clients` clients at once, three by default" |
| `docs/reading-guide.md:82` | `:85` | "a bounded number of clients" |

No two live pages contradict each other on the cap, its default of
three, its minimum of one, the eviction order, the farewell, the
deadline, the fixed size, the clipboard rules or the
one-channel-per-type rule. That is a real result and it is the one
the phase's central question asked for: the work left is where the
rules *live*, not whether they are right.

### 2. The table says seven places and has eight rows

`PLAN-multi-client.md:47-57`. Corrected at source in this plan's
commit, along with the stale line numbers above.

### 3. The arbitration rules are spread over four sections and two pages

| Rule | Where it is stated today |
|---|---|
| Cap, eviction, farewell | `running.md:539-554`, under *Listeners, TLS and the loopback rule* |
| What the evicted client loses, and when | `running.md:555-581` |
| The quiet deadline | `running.md:563-581` |
| Input interleaves | `running.md:584-586` |
| One channel per type | `running.md:588-589` |
| Clipboard: four rules, two limits | `running.md:730-753`, under *Clipboard* |
| The size is fixed | `running.md:855-870`, under the resize prose |
| Lock keys | `xrdp.md:299-304` only, framed as RDP beside SPICE |
| Per-session metrics | `running.md:1270-1273` |

A dedicated page is therefore a new synthesis and partly a move,
not a move alone. Phase 3d's own step text said "do **not** write
the `docs/` page that gathers all three rules in one place, which
is phase 5's", so the page is owed, as the master plan says.

`docs/` today holds `development.md`, `index.md`, `own-session.md`,
`performance.md`, `performance/flow-control-baseline.md`,
`plans/`, `reading-guide.md`, `releasing.md`, `running.md` and
`xrdp.md`. Names are lowercase, hyphenated and topic-named, and
`docs/index.md:20-48` is a bullet list of the form
`- [Title](file.md) - description`.

### 4. One live andris document still promises one client

`PLAN-x11-desktop.md:122`: "**One client at a time.** A new
connection replaces the old one, as spice-server does." The
cross-reference two bullets below it already says this plan
reverses it, so the file contradicts itself rather than the rest
of the tree. `:1019` lists "several simultaneous viewers" under
Future work, which this plan has now shipped.

### 5. The kerbside debt is narrowing, not reversal, and larger than the note said

Of the four places the previous session's note named, one line
number is wrong and two have moved; three further places were
missed. None of them mentions andris:

| Place | What it says | About |
|---|---|---|
| `docs/console-sources.md:256` | "Only one client is served per VM at a time" | A SPICE server, generic |
| `docs/console-sources.md:370` | "qemu's SPICE server serves one client at a time, as it does for any SPICE client" | qemu, overreaching in the last clause |
| `docs/proxy-architecture.md:523` | "a SPICE server serves one client at a time" | Generic |
| `docs/testing.md:1447` | "qemu's SPICE server serves one client at a time" | qemu on real PVE |
| `docs/use-cases/ovirt.md:124` | "SPICE servers serve one client at a time ... This is how SPICE behaves" | Generic |
| `docs/use-cases/proxmox.md:117-118`, `:326` | "qemu's SPICE server ... as qemu's SPICE server does for any client" | qemu |
| `docs/direct-qemu-harness.md:294` | "qemu's spice-server serves one client at a time" | qemu |

The note's `testing.md:1148` is now an unrelated section. Kerbside
has no andris console source -- `console-sources.md` does not
mention andris at all, and kerbside's own references to it are in
its testing and performance pages -- so none of these is wrong
*today*. What is wrong is the generalisation: four of them say
SPICE servers behave this way rather than that qemu's does, and
andris is a SPICE server in the same organisation that does not.
The master plan's claim that they "will be wrong for an andris
backend" is corrected at source to say what they actually need,
which is narrowing.

### 6. `ARCHITECTURE.md` is already done

The phase 5 section says it "changes because the shape of the
system changed -- the session registry row and the design
commitments". Phases 1 to 3 already edited both: row 24, row 26
and the commitment at `:206-208`. What phase 5 owes it is a link
to the new page and nothing else. Corrected at source.

### 7. One wording drift, and it is not a contradiction

`README.md:34` says "a few clients at once" where `AGENTS.md` and
`docs/index.md` say "several". Both are true. Decision 6 settles
it rather than leaving a reader to wonder whether the difference
means something.

### Corrected at source in this plan's commit

The master plan's phase 5 section (`:519-532`), its "seven places"
table (`:45-57`) and its answer to open question 5 (`:326-336`)
are all edited by the planning commit, so the next reader does not
trip over them: the eight rows are called eight, their line numbers
are current, the `ARCHITECTURE.md` claim says what is actually
owed, and the kerbside paragraph names the seven current places
and says they need narrowing rather than reversal.

## Decisions

### 1. The page is `docs/several-clients.md`

It is named for the master plan's own title, lowercase and
hyphenated like `own-session.md` and `reading-guide.md`.

`sharing.md` was the obvious alternative and is rejected: andris
already has two pages about *sharing a desktop with an existing
session* -- `own-session.md` and `xrdp.md` -- and a page called
`sharing.md` would be read as a third. `multiple-clients.md` says
the same thing in a longer word. The page's title is "Several
clients at once".

### 2. One home per fact: the page owns what is only true of more than one client

This is the boundary, and every later decision follows from it:

> A fact that is true when one client holds the desktop stays
> where it is. A fact that exists only because more than one
> client holds it moves to the new page.

Applied to the survey's table that puts the cap, the eviction, the
farewell, the quiet deadline, the interleaving of input, the
clipboard's four rules and two limits, the fixed size and the
lock-key rule on the new page; and it leaves in `running.md` the
flag reference, the handshake timings, the one-channel-per-type
rule (a relink of a channel type replaces it with one client too),
the resize *rate limit* (three at once, one more every two
seconds, which applies to a lone client), and the clipboard's
single-client behaviour.

**This is the decision a reviewer is most likely to argue with**,
because it splits `docs/running.md`, which is the operator's one
manual, and it does so along a line an operator does not think in:
somebody reading about the clipboard now has to follow a link to
learn what a second client does to it. Three things decide it the
other way. The rules are not where anyone would look for them
today -- the cap and the eviction are filed under a heading about
listeners and TLS, which is about sockets. The phase's own
definition of done forbids a fact being stated in two places, so
the choice is between moving and linking, and a page of links
states nothing, which is not what the master plan asked for. And
the boundary is checkable: step 5c's sweep can test it, where
"put the multi-client prose roughly together" cannot be tested at
all.

### 3. The rules move; nothing is restated

At each old site the move leaves one sentence naming the rule's
existence and a link, not a summary. A summary is a second
statement of the fact, which is what the phase exists to remove,
and the summary is the copy that goes stale. The flag table's
`--max-clients` and `--client-timeout` rows (`running.md:69-70`)
keep their one-line description of what the flag does and have
their `(see ...)` cross-reference repointed at the new page.

### 4. The lock-key rule is read from the code before it is written down

`xrdp.md:299-304` says "lock keys follow whoever synchronised
last", framed around an RDP client and a SPICE client sharing one
desktop. The same rule should hold between two SPICE clients, but
"should" is how a wrong sentence gets written: the mechanism is
`KEY_MODIFIERS` against the desktop's lock state
(`andris/src/server/inputs.rs:3-18`, and the `INPUTS_INIT` read at
`:86-93`), and whether two clients fight over it depends on what
andris does with a second session's `KEY_MODIFIERS`. Step 5a reads
it and records what the code does; step 5b writes that, not
`xrdp.md`'s wording.

### 5. The two causes of a refused resize are distinguished

A resize can be refused because more than one client holds the
desktop (`running.md:855-870`, this plan's phase 3) or because the
X server will not resize at all, which is what xorgxrdp does
(`xrdp.md:312-322`). An operator who hits one and reads about the
other will conclude andris is broken. The page names both and says
which is which.

### 6. The live documentation says "several clients at once", and names the cap where there is room

`README.md`'s "a few" becomes "several", so the three one-line
summaries match. Where there is room for a sentence rather than a
clause -- `ARCHITECTURE.md`, `docs/index.md`'s entry for the new
page, the page itself -- the text names the flag and its default:
"up to `--max-clients` clients at once, three by default". The
summaries are not where the number is maintained; the page is.

### 7. Kerbside is narrowed in its own pull request, in kerbside

Its seven places become statements about the hypervisor's SPICE
server -- qemu's, or oVirt's -- rather than about SPICE servers in
general, and the two clauses that generalise explicitly ("as it
does for any SPICE client", "This is how SPICE behaves, not
something kerbside adds") are narrowed with them. Nothing is said
about andris: kerbside has no andris console source, and a
sentence about a backend it cannot be configured with would be
documentation of a thing that does not exist.

It lands as its own pull request in `shakenfist/kerbside` and is
recorded in the master plan's `Merged` cell as `kerbside <sha>
(#pr)`, which the push-audit shared block provides for, and is
audited there rather than by this plan's phase 6.

### 8. The consistency check is a command in this plan, not a script in the repo

The definition of done needs a falsifiable test for "no fact about
client count is stated differently on two pages". The commands are
written out in the Definition of done and their output goes in the
Execution notes.

They are not committed as `scripts/check-client-count-docs.sh`. A
grep over prose is a check that rots: it passes on the day it is
written, and the next page that phrases the rule differently makes
it either fail for a legitimate change or pass over a real drift.
This repository's standing consistency checks live in
`shakenfist/development`'s audit framework and are run daily
against every repository; a one-repository grep script with no CI
job behind it is neither of those. Future work records the idea of
an audit check for it.

The sweep's scope is the live documentation: `README.md`,
`AGENTS.md`, `ARCHITECTURE.md` and `docs/*.md`, excluding
`docs/plans/` for the reason in Scope.

## Step plan

The steps run **in sequence**. 5b writes what 5a establishes, 5c
checks what 5b produced and cannot run before the page exists, and
5d is in another repository and depends on none of them -- it runs
last so that a reviewer sees the andris change settled first.

| Step | Effort | Model | Isolation | Brief for sub-agent |
|------|--------|-------|-----------|---------------------|
| 5a | medium | sonnet | none | Establish the facts, change no documentation. Read decisions 2 and 4 first. For each rule in the survey's table in *What the survey found* finding 3, read the code that implements it and record in this plan's Execution notes, as a table: the rule, the file and line that implements it, the file and line that states it today, and whether the two agree. The code to read is `andris/src/server/session.rs` (the registry, the cap and which session is evicted), `andris/src/server/main_channel.rs` (the farewell: `NOTIFY` then `DISCONNECTING`, and the quiet deadline), `andris/src/server/agent.rs` (the clipboard mailbox -- `:510` reads the registry to reach the other sessions', and `:1353` is the comment on why andris hands text over itself -- and the resize refusal), and `andris/src/server/inputs.rs:3-18` and `:86-93` (the lock state at `INPUTS_INIT` and what `KEY_MODIFIERS` does to it). The tests in `andris/tests/multi_client.rs` and `andris/tests/liveness.rs` say what the rules are asserted to be; read them as the specification they are. **The lock-key question is the one that is genuinely open** (decision 4): `docs/xrdp.md:299-304` states the rule for an RDP client beside a SPICE one, and what step 5b needs is what happens when a *second SPICE client* sends `KEY_MODIFIERS` that differs from the desktop's lock state -- does the desktop follow the last client to synchronise, do the two fight, and is there any per-session state at all? Answer it from the code and say which function decides it. Also propose, in the Execution notes, the outline of `docs/several-clients.md`: its headings in order, and which rule each one carries, applying decision 2's boundary to the survey's table. Do not create the page, do not edit `docs/running.md`, `docs/xrdp.md` or any other document, and do not change `andris/src/`. If the code and a current document disagree, say so plainly in the notes and stop rather than fixing either -- that is a finding for the management session, not a step. Commit: "Record the sharing rules the code enforces." |
| 5b | high | opus | none | Write the page and move the rules into it. Read decisions 1, 2, 3, 4, 5 and 6, and step 5a's fact table and outline, which the management session will have approved before you start (see the Back brief gate). Create `docs/several-clients.md`, titled "Several clients at once", stating every rule that is only true when more than one client holds the desktop: the cap and its default and minimum, which session is evicted and what "quiet" means, the farewell (`NOTIFY` with severity warn and visibility high, then `DISCONNECTING` with `SPICE_LINK_ERR_OK`) and why a client should read it as deliberate, the quiet deadline and why a timed-out session gets no farewell, the fixed desktop size and the two causes of a refused resize (decision 5), the clipboard's four rules and its two limits, the lock keys as step 5a found them, and the interleaving of input. The prose to move is at `docs/running.md:539-554`, `:555-581`, `:584-586`, `:730-753` (the "More than one client" paragraph and the two that follow it) and `:855-870`, and the lock-key sentence at `docs/xrdp.md:299-304`. **Move it; do not restate it** (decision 3) -- the existing prose is good and most of it should arrive on the new page close to intact. At each old site leave one sentence naming the rule and linking to the page, and repoint the `(see ...)` cross-references on the `--max-clients` and `--client-timeout` rows of the flag table (`docs/running.md:69-70`), which currently point at *Listeners, TLS and the loopback rule*. What stays in `running.md`, and must not be moved: the flag table rows themselves, the handshake timings at `:536-537`, the one-channel-per-type rule at `:588-589`, the resize rate limit at `:872-890`, the per-session metrics at `:1270-1273`, and everything in the Clipboard section that is true of a single client. `xrdp.md:312-322`, on xorgxrdp refusing every resize, stays where it is; the new page distinguishes the two causes and links to it. Add the page to `docs/index.md`'s documentation index (`:20-48`), following the bullet form `- [Title](file.md) - description` and placing it after the `running.md` and `xrdp.md` entries; link it from `ARCHITECTURE.md`'s session-registry row (`:24`) and its design commitment (`:206-208`), which already say the right thing and need a pointer, not a rewrite. Do not add a row to `docs/reading-guide.md`: it tracks source files for review, not documentation. Do not change `andris/src/`. Commit: "Gather the sharing rules on one page." |
| 5c | medium | sonnet | none | Retire the commitment and sweep. Read decisions 6 and 8. (i) In `docs/plans/PLAN-x11-desktop.md:122`, retire the commitment in place rather than deleting it: keep what it said, and say that `PLAN-multi-client.md` reversed it and when, in the shape the cross-reference three lines below at `:125` already uses. That plan is Complete, so this is an annotation of a record, not a change of intent. At `:1019`, where "several simultaneous viewers" is listed under Future work, say it shipped and name the plan. (ii) `README.md:34` says "a few clients at once"; make it "several clients at once", matching `AGENTS.md:11-12` and `docs/index.md:13-15` (decision 6). (iii) Run the sweep in this plan's Definition of done -- all four commands -- and paste their output into the Execution notes. Every one must come back clean; if one does not, fix the document it names if the fix is a wording change, and if it is anything larger, stop and report. The scope is `README.md`, `AGENTS.md`, `ARCHITECTURE.md` and `docs/*.md`, never `docs/plans/`: five pre-multi-client phase plans legitimately still say one client, and rewriting them is out of scope. Then fill in this plan's own fact-ownership table in the Execution notes, naming for each of the nine rules the one file that now states it. Commit: "Retire the one-client commitment." |
| 5d | medium | sonnet | none | Narrow kerbside's claims. **This step works in `shakenfist/kerbside`, not andris**, on its own branch and its own pull request; create the branch from an up-to-date `develop` there and do not touch andris in this step. Read decision 7. Seven places state as general to SPICE servers a limit that is true of the hypervisors kerbside reaches but not of SPICE servers as a class, andris being the counter-example: `docs/console-sources.md:256` ("Only one client is served per VM at a time ... the SPICE server drops the first"), `docs/console-sources.md:370` ("as it does for any SPICE client"), `docs/proxy-architecture.md:523` ("a SPICE server serves one client at a time"), `docs/testing.md:1447`, `docs/use-cases/ovirt.md:124` ("SPICE servers serve one client at a time ... This is how SPICE behaves, not something kerbside adds"), `docs/use-cases/proxmox.md:117-118` and `:326`, and `docs/direct-qemu-harness.md:294`. Verify each line before editing it -- kerbside moves, and three of these line numbers already drifted once. Narrow each to name the server it is about: qemu's SPICE server where the context is qemu or Proxmox, the hypervisor's where it is oVirt, and "the hypervisor's SPICE server" where the context is generic. The two clauses that generalise explicitly go with them. **Do not mention andris**: kerbside has no andris console source (`docs/console-sources.md` does not mention andris at all), and a sentence about a backend it cannot be configured with documents something that does not exist. Where a statement is already qemu-specific and accurate, leave it. Run `pre-commit run --all-files` in kerbside before proposing the commit. Commit: "Narrow the one-client claim to the hypervisor." Then record the merge in andris's `docs/plans/PLAN-multi-client.md` Execution table as `kerbside <sha> (#pr)` beside this phase's own merge, as the push-audit shared block provides for. |

## Risks and mitigations

| Risk | Mitigation |
|---|---|
| The move leaves a gap: an operator looking up eviction in `running.md` finds only a link, and gives up | Decision 3 leaves a sentence naming the rule at each site, and the flag table keeps its one-line description of each flag. Step 5c's sweep checks that no fact exists *only* as a link: each of the nine rules must name the one file that states it |
| The page restates rather than moves, and the two copies drift | The management session reviews the diff for `running.md`: the prose the page gains should be the prose `running.md` loses, close to intact. A page that is mostly new sentences about old rules has restated them |
| The lock-key rule is written from `xrdp.md`'s framing and is wrong between two SPICE clients | Decision 4 and step 5a: the rule is read from `inputs.rs` first and recorded in the Execution notes, and the management session checks that answer against the code before step 5b writes it down |
| Kerbside's documentation is being edited by another session while 5d runs | 5d checks kerbside's open pull requests before branching, and verifies each line before editing it; the change is seven wordings in seven files, so a conflict is cheap to redo |
| The sweep's greps pass because they test the phrasing the sweep's author used | The commands test for the *old* phrasing's absence and for the cap's number, which are what a drift would have to reintroduce; and the fact-ownership table, not the greps, is what proves one home per fact. Decision 8 says why this is not committed as a script |

## Definition of done

- [ ] `docs/several-clients.md` exists, titled "Several clients at
      once", and states the cap, the eviction, the farewell, the
      quiet deadline, the fixed size, the clipboard's four rules
      and two limits, the lock keys and the interleaving of input.
- [ ] It is linked from `docs/index.md`'s documentation index,
      from `docs/running.md` at each site a rule moved from, and
      from `ARCHITECTURE.md`'s session-registry row and design
      commitment.
- [ ] Each of those nine rules is stated in exactly one file under
      the sweep's scope, recorded as a fact-ownership table in the
      Execution notes naming the file for each.
- [ ] No live document states that andris serves one client at a
      time:

      grep -rn 'one client at a time\|one client is served\|one session at a time' \
          README.md AGENTS.md ARCHITECTURE.md docs/*.md

      returns nothing.

- [ ] Every live document that names the cap's default agrees on
      three, and none names a different number:

      grep -rno 'max-clients[^.]\{0,80\}' README.md AGENTS.md ARCHITECTURE.md docs/*.md

      with every hit that names a default naming three.

- [ ] The client-count claim is consistent across the one-line
      summaries:

      grep -n 'clients at once' README.md AGENTS.md docs/index.md

      with all three saying "several clients at once".

- [ ] No rule exists only as a link:

      grep -c 'several-clients.md' docs/running.md docs/xrdp.md ARCHITECTURE.md docs/index.md

      is non-zero for each, and each site named in step 5b's brief
      carries a sentence naming the rule as well as the link.

- [ ] `PLAN-x11-desktop.md:122` says the commitment was reversed
      and names `PLAN-multi-client.md`; `:1019` says the Future
      work entry shipped.
- [ ] Kerbside's seven places name the server they are about, and
      none of them mentions andris. Its pull request is merged and
      recorded in this plan's master `Merged` cell as `kerbside
      <sha> (#pr)`.
- [ ] `pre-commit run --all-files` passes in both repositories.
- [ ] `make lint` and `make test` pass in andris. No file under
      `andris/src/` changed, which `git diff --stat develop --
      andris/src/` shows as empty.
- [ ] The master plan's success criterion "no page says andris
      serves one client at a time while another says it does not"
      is ticked, naming where it was checked.

## Back brief

Before executing any step of this plan, please back brief the
operator as to your understanding of the plan and how the work you
intend to do aligns with that plan.

Two gates need the management session before work continues past
them:

- **Step 5a's outline and fact table, before step 5b starts.** The
  page's headings and the boundary decision 2 draws are cheap to
  argue about on a page of notes and expensive to argue about once
  `docs/running.md` has been cut up. The lock-key answer is
  reviewed here too, against the code, because step 5b writes it
  down as fact.
- **Step 5d's pull request against kerbside.** It is a second
  repository, and a pull request there is the operator's to open.

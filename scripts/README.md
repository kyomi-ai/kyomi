# Kyomi Scripts

All scripts are organized by environment. **Every script is environment-specific** - no ambiguity about which database/services they target.

## Standalone diagnostics

- **[`tokio-starvation/`](tokio-starvation/README.md)** — Measures axum health
  latency while deliberately blocking Tokio workers, without application services.

## Repo setup

- **`setup-hooks.sh`** - Run once per clone to enable the tracked git hooks
  in `.githooks/`; the setting is shared with every worktree of that clone.
  See root `CLAUDE.md` "Setup".

- **`connect-install.sh`** - Kyomi Connect installer (`sh`, with `--token` and
  `setup`). Requires and verifies the release `.sha256` before installing; a
  missing or empty checksum, or no `sha256sum`/`shasum`, stops the install.
  Self-tested by `connect-install-test.sh` (run in CI), which rewrites the
  install directory into a temporary directory and stubs curl, uname and sudo.

- **`release-macos-desktop.sh`** - Builds the macOS desktop installer by hand
  on an Apple-silicon Mac and uploads it to a release (KYO-991: the macOS leg
  of `desktop.yml` ran past its 300-minute limit, so that workflow builds
  Linux and Windows only). `release-macos-desktop.sh <tag>` builds a clean
  checkout of the tag with the pinned tools and the CI leg's steps and
  settings, checks the dmg's app is arm64-only and ad-hoc signed, and runs
  `gh release upload`; `--dry-run <ref>` does everything but upload. Exit
  codes: `0` success, `2` usage, `1` any failed step or missing tool. Argument
  handling, failure paths and the pin lookups are self-tested by
  `release-macos-desktop-test.sh` (run in CI); the build itself is exercised
  by a `--dry-run` on a Mac. See `kyomi-private/docs/RELEASING.md`.

- **`mine-review-logs.sh`** - Locates recent code-review logs for the
  coding-standards-mining step (KYO-373 / KYO-386), from any worktree.
  `docs/review-logs/` is **intentionally untracked and machine-local** —
  `.gitignore` excludes `docs/*` except `docs/product/`, because review
  logs are audit findings (some describing still-open issues) that must
  not be published from this public repo. That means the directory only
  exists in whichever clone has actually accumulated review runs; it is
  never present in a fresh clone and is invisible to any linked worktree
  unless this script is used to find it. Run it as
  `scripts/mine-review-logs.sh [days]` (default `7`, must be a positive
  integer) — it walks up to the canonical clone via
  `git rev-parse --path-format=absolute --git-common-dir`, so it works
  identically from the main checkout or any worktree. Matching log paths
  (filtered by the `YYYY-MM-DD.md` filename, not mtime) print one per line
  on stdout, oldest to newest; human-facing status goes to stderr.
  **Exit-code contract:** `0` means `docs/review-logs/` was found (the
  stdout list may legitimately be empty — a quiet review week is not an
  error); `2` means the directory doesn't exist in the canonical clone at
  all, which is the loud-failure signal a caller must report as an
  explicit skip rather than silently continuing past; `1` is a usage error
  (bad argument, or not run inside a git repository).

- **`append-review-log.sh`** - The write-side counterpart to
  `mine-review-logs.sh` (KYO-396): appends a code-review entry (read from
  stdin) to the canonical daily review log, from any worktree, so the
  location is a property of the tooling instead of agent compliance with
  an instruction (KYO-387 fixed the same failure by rewriting an
  instruction in `~/.claude/agents/code-review-architect.md`; that held
  only as long as every invocation followed it, and several didn't —
  KYO-371, KYO-397). Run it as `some-command | scripts/append-review-log.sh`
  or with a heredoc; it takes no arguments and appends to
  `<canonical-root>/docs/review-logs/$(date +%F).md`, creating the
  directory and/or file if absent. Concurrent-ish appends (e.g. two review
  cycles for the same ticket, running from different worktrees) are
  serialized with `flock` so entries never interleave and always land in
  one file in call order. **Exit-code contract:** `0` success; `2` means
  stdin was empty (or whitespace-only) — refused rather than writing a
  blank entry; `1` is a usage/environment error (unexpected arguments, not
  inside a git repository, or git older than 2.31). Self-tested by
  `scripts/append-review-log-test.sh`, including a worktree-cwd
  reproduction of the exact gap KYO-396 was filed to close.

- **`lib/canonical-root.sh`** - Shared helper, meant to be `source`d rather
  than run directly. Provides `resolve_canonical_root` and
  `resolve_review_logs_dir`, used by both `mine-review-logs.sh` (read side)
  and `append-review-log.sh` (write side) so the
  `git rev-parse --path-format=absolute --git-common-dir` resolution and
  the on-disk review-log path exist in exactly one place. `resolve_review_logs_dir`
  is the single point of change if KYO-394 moves the canonical location.

- **`check-ticket-in-flight.sh`** - Answers one question before an
  autonomous worker claims a backlog ticket: *is anyone else already
  working on this?* (KYO-422, fixing the double-pickup of KYO-416 that
  produced conflicting PRs #367/#368). Checks remote branches
  (`git ls-remote --heads`), pull requests (`gh api --paginate`, matched on
  the head ref only — never PR body or title, see the script header for
  why that was tried and reverted, KYO-471), local worktrees
  (`git worktree list`), and local branches (`git branch --list`). The
  **Scope (KYO-910):** when invoked from a known project origin, all
  checks sweep `kyomi-ai/kyomi`, `kyomi-ai/kyomi-connect`,
  `kyomi-ai/kyomi-private`, `chartml/chartml`, and `kyomi-ai/kode`.
  Canonical clones live under `${KYOMI_REPOS_ROOT:-$HOME/repos}`; this
  explicit root also works from linked worktrees under `/tmp`. The invoking
  clone is included even when separate from its canonical clone. Every
  declared clone must exist with the expected origin identity; missing,
  mismatched, unreachable, or unreadable siblings make the sweep exit `3`.
  The root override relocates the whole scope and cannot omit repositories.
  Other project origins retain visibly announced single-repository behavior.
  Evidence is grouped by repository identity and checkout path. Self and
  ignored-branch exclusions apply only within the invoking repository;
  identically named sibling branches remain evidence. Recycled-key,
  rework-target and tombstone classification is isolated per repository.
  **Completed work:** a merged PR is visibly classified as completed only
  after its merge SHA is verified reachable from the freshly fetched remote
  default branch in a unique verification ref, removed using its exact SHA.
  Every verified head is retained when multiple merged PRs reuse a branch.
  Surviving remote/local refs must exactly equal a verified PR head SHA; local worktrees must also have clean tracked and untracked status.
  This supports squash merges without assuming branch ancestry. Later
  commits, dirty trees, open PRs reusing the branch, and live or uncertain
  pickup reservations for competing completed artifacts remain blocking.
  Self-excluded artifacts do not turn the caller’s own reservation into a
  competing claim. When other completed residue exists in the same clone,
  owned locks are recognized only from exact ticket/branch/absolute-workspace
  metadata matching the invoking checkout's current self branch: protocol
  `backlog-fast-locks/<TICKET>/owner.json` (or JSON `owner`) must also name
  `session_id` and `created_at`; held launcher locks use
  `ticket-agent/<TICKET>.json` with `session_id`. Missing, malformed or
  mismatching ownership stays blocking; sibling locks never inherit self.
  Failed verification exits `3`.
  Clean completed trees remain nonclaims even when recent activity or ignored
  files prevent retirement. The guard fetches Git metadata but never removes
  artifacts or changes checkouts; use the separate cleanup helper below.
  The last two exist because a worker whose run dies between `git commit` and
  `git push` leaves a complete implementation visible only locally
  (KYO-471). Run it **twice** per ticket: once at pickup, and again
  immediately before dispatching code review — the second call is what
  catches two workers who were both already past the claim point when
  they started, which is exactly how KYO-416 happened. Usage:
  `scripts/check-ticket-in-flight.sh <TICKET> [--remote <name>] [--ignore-branch <name>]... [--self <branch>]`,
  where `TICKET` is `KYO-422`, `kyo-422`, or `422` (equivalent). **Exit-code
  contract:** `0` — clear, **the only code that permits claiming the
  ticket**; `1` — work in flight found, do not claim; `2` — usage error,
  including a malformed `KEY_RESTART_CUTOFF` (KYO-607); `3` — a check could
  not be completed (remote unreachable, `gh` missing
  or failing, **a pagination that stopped part-way through**, a PR row
  that did not split into five usable fields — KYO-607, or a PR row whose
  rework-label flag was anything other than the literal `0`/`1` — KYO-778)
  and must be treated exactly like `1`, never like `0` — the script fails closed by design,
  since a false "clear" costs a full duplicate implementation while a false
  "in flight" costs one skipped cycle. **The PR listing has no size ceiling
  (KYO-703).** It paginates to completion, so there is no truncation
  condition to detect and no limit to raise. Before KYO-703 the fetch was
  `gh pr list --limit $PR_LIST_LIMIT` guarded by a "rows == limit" check;
  when the repo reached exactly the default of 500 PRs that guard tripped on
  every invocation and every backlog worker was blocked at the claim step,
  reporting clean runs while claiming nothing. If pagination fails part-way,
  `gh` emits the rows it already fetched *and* exits non-zero; the script
  discards them and exits `3` rather than answering from a partial listing.
  **`--self <branch>` makes self-exclusion cwd-independent (KYO-593):** the
  script's default self-exclusion is derived from
  `git rev-parse --abbrev-ref HEAD` in the invoking shell's cwd, which is
  right at pickup (cwd is the canonical clone the worker claims the ticket
  from) but wrong for the pre-review call if the caller's implementation by
  then lives in a worktree while its shell is still sitting elsewhere —
  cwd-derived exclusion then resolves to the wrong branch (often `main`,
  which the script already discards) and the caller's own finished work
  reads as somebody else's. `--self <branch>` names the caller's own ticket
  branch explicitly instead of inferring it from cwd, so the check works
  from any directory. Unlike `--ignore-branch`, which is an unvalidated
  operator escape hatch, `--self` **is validated** against the ticket
  (`matches_ticket`, exit `2` if it doesn't match) — it changes only *how*
  the caller's own branch is identified, never adding suppression power
  `--ignore-branch` doesn't already have, so it cannot become a silencer for
  a genuine competitor's branch. **Operational rule:** the pickup call needs
  no flag (cwd-derived exclusion is correct there); the pre-review call
  should pass `--self "$BRANCH"` so it works regardless of which directory
  it happens to run from.
  **Honours `STRANDED.md` tombstones (KYO-529):** the local-worktree check
  and the local-branch check for /backlog-fast Step 0.5's stranded-claim
  recovery deadlocked each other — Step 0.5 deliberately preserves a dead
  run's worktree for salvage, and a preserved dead worktree is otherwise
  indistinguishable from a live worker's, so the ticket went back to
  Backlog looking available and was never picked up again (KYO-448 twice,
  KYO-463). A worktree matching the ticket whose root holds a valid
  tombstone — written by `mark-worktree-stranded.sh`, below — is reported
  separately as *preserved*, not counted as a hit, and printed under its
  own heading (`PRESERVED STRANDED WORK`) on every verdict so the
  unsalvaged work is never silently forgotten. `STRANDED.md` only ever
  suppresses local evidence: it never suppresses a PR, and never suppresses
  a remote branch by itself.
  **Also honours `stranded/` remote and local branches (KYO-567):** a
  worker that gets as far as `git push` and then dies leaves a pushed
  branch with no PR forever — check 1 previously reported it in flight
  permanently, since there is no PR for /merge-sweeper to close and Step
  0.5's stranded check never reaches it. `mark-branch-stranded.sh`, below,
  renames such a branch on the remote (and locally, when safe) to
  `stranded/<branch>`. Unlike a local `STRANDED.md`, a `stranded/` ref
  lives on the remote itself and can only be created by something with
  push access, so it clears the bar to suppress a *remote*-branch hit too
  (check 1), not just local evidence — see the script's own header for the
  durability rule this follows. It still never suppresses a PR hit (check
  2); `mark-branch-stranded.sh` itself refuses to tombstone any branch that
  has one. Self-tested by `scripts/check-ticket-in-flight-test.sh`,
  including a real simulated double-pickup against a throwaway bare git
  remote (the KYO-422 acceptance criterion), real `git worktree add`
  fixtures for the `STRANDED.md` cases, an interop check that a ref
  `mark-branch-stranded.sh` actually created is honoured here, and (KYO-593)
  a fixture that reproduces the cwd-dependence bug from a checkout sitting
  on `main` and shows `--self` clears it while a second worker's worktree
  for the same ticket still blocks.
  **Ignores pre-restart ticket keys (KYO-607):** Trakkt's key numbering was
  restarted in May 2026, so nine keys — 288, 289, 293, 294, 297, 298, 299,
  300, 301 — are shared between retired-numbering work and unrelated
  current tickets. Because the PR check counts a **merged** PR and matches
  on branch name, each of those keys was blocked *permanently*, not for a
  cycle: the affected ticket sat in Backlog looking available while every
  worker honouring the gate skipped it forever (KYO-299 is the confirmed
  instance — PR #37, merged 2026-05-09, versus a ticket created
  2026-08-03). The discontinuity is a one-time event at a fixed instant:
  PRs #5–#39 (through `2026-05-09T08:44:14Z`) use the retired numbering,
  and #41 (`2026-05-13T09:25:07Z`) is the first PR of the restarted
  numbering. No ticket-keyed PR exists in the four-day gap between them, so
  every instant in that gap classifies the corpus identically. A PR created
  before the env-overridable
  `KEY_RESTART_CUTOFF` is therefore classified as a pre-restart key reuse
  rather than a hit, and its branch is classified the same way wherever
  checks 1, 3 and 4 find it. Querying Trakkt for the ticket's own
  `created_at` — the more obvious fix — is not available to a shell script:
  Trakkt is reachable only as an OAuth MCP endpoint, with no CLI and no API
  token. **Nothing is suppressed:** every such PR and branch is still
  printed, under its own `PRE-RESTART KEY REUSE` heading, on every verdict
  and without ever affecting the exit code — the same reporting contract as
  `PRESERVED STRANDED WORK` above, and the reason this satisfies the rule
  that nothing in this workflow may make a PR invisible. Fail-closed
  behaviour is unchanged: a PR whose `createdAt` is missing or unparseable
  is treated as **not** pre-restart and still blocks, and if `gh` fails the
  classification is empty so matching branches still count as hits on top
  of the exit `3` the failure already forces. Keys 293 and 294 remain in
  flight after the fix, correctly — they also have legitimate
  current-numbering PRs (#321, #322).
  **Distinguishes a rework-target PR from a live worker's PR (KYO-778):**
  `/merge-sweeper` deliberately leaves a rejected PR **open** when it routes
  a ticket back for rework — "the old PR stays open" — so, before this fix,
  that PR (and its still-live remote head branch) was itself an unconditional
  in-flight hit on *every* rework ticket, by construction. The signal is a
  GitHub PR label, `rework-requested` (`REWORK_LABEL` in the script),
  applied by `/merge-sweeper`'s own Step 6 the moment it routes a PR back.
  **Removing the label is the claim** — the rework worker removes it when it
  picks the ticket back up, so a second check afterward sees an ordinary
  unlabelled open PR and gets exit `1`, same as any other hit. A PR only
  classifies as a rework target if it is **OPEN and carries the label**;
  closed PRs remain hits; merged PRs require the completion checks above,
  regardless of the label.
  The PR's exact remote head branch (check 1) is classified the same way —
  the label lives on the PR, not the branch, so check 1 reads it out of a
  branch list check 2 populates, the same mechanism `RECYCLED_BRANCHES`
  uses for pre-restart keys. **Local worktrees and local branches (checks 3
  and 4) are never suppressed by the label**, even one with the identical
  branch name — a remote label describes what `/merge-sweeper` saw, not
  what is sitting on this machine, and local evidence of a physically
  present worker must never be hidden by it. **The durability rule is
  unweakened:** a `rework-requested` PR is still printed, under its own
  `REWORK TARGET(S)` heading, on every verdict — it is reclassified, not
  suppressed, the same distinction `PRESERVED STRANDED WORK` and
  `PRE-RESTART KEY REUSE` already draw. Fail-closed behaviour applies to
  the new 5th TSV column the same way it applies to the other four: a row
  whose label flag is not exactly `0` or `1` is a row the PR check could not
  read, and forces exit `3` rather than being read as "not labelled."

- **`mark-worktree-stranded.sh`** - The writer side of the KYO-529 tombstone
  above: writes `STRANDED.md` at a preserved worktree's root so
  `check-ticket-in-flight.sh` stops reading it as a live claim. Keeping the
  marker's format in one script, rather than restating it in prose across
  the skill files that call it, follows the same KYO-422 principle the
  check script itself is built on. Usage:
  `scripts/mark-worktree-stranded.sh <TICKET> [--worktree <path>] [--note <text>]`
  — `TICKET` accepts `KYO-529`, `kyo-529`, or `529`; `--worktree` defaults
  to the current worktree's root; `--note` is optional free text (why the
  run died, what's left to salvage) appended to the marker body. Refuses to
  write to the primary worktree (compares `git rev-parse --git-dir` against
  `--git-common-dir`) and refuses a worktree on branch `main` or in
  detached HEAD — writing this file at the canonical clone's own root, or
  tombstoning a state this workflow never produces, would be a bad day.
  Overwriting an existing marker is allowed and idempotent (a stderr
  warning says so). **Exit-code contract:** `0` success; `1` error
  (primary worktree, branch `main`/detached HEAD, git predates 2.31, or the
  write itself failed); `2` usage error. Self-tested by
  `scripts/mark-worktree-stranded-test.sh`, including an interop check that
  `check-ticket-in-flight.sh` actually honours a marker this script wrote.

- **`retire-worktree.sh`** - The ONLY supported way to remove a linked
  `kyomi-wt-*` worktree (KYO-733, after a bulk cleanup ran
  `git worktree remove` on a live agent's tree and lost its staged,
  uncommitted work, and separately deleted a tree explicitly tombstoned
  with `STRANDED.md`). `ps` alone is a known-insufficient liveness signal —
  an agent sitting between tool calls has no child process in the tree at
  all — so this script refuses removal, reporting EVERY reason found (not
  just the first), when any of: (a) a file outside `target/` and `.git`
  was modified in the last 30 minutes; (b) a process (other than this
  script's own PID and its direct children) has its cwd inside the tree —
  corroboration, not the sole signal, but still a refusal on its own; (c)
  `git status --porcelain` is non-empty; (d) HEAD has commits unreachable
  from any `origin` remote-tracking ref, checked after `git fetch --prune
  origin` so a stale tracking ref for a since-deleted remote branch can't
  read as "pushed"; (e) a `STRANDED.md` tombstone is present. Usage:
  `scripts/retire-worktree.sh <path>` or
  `scripts/retire-worktree.sh --force <path> <path>` — `--force` overrides
  reasons (a)-(e) (printing each one it overrides) once a human has
  confirmed the work is safe to discard (e.g. the PR merged and the remote
  branch was since deleted, which reads as unpushed by design). It never
  overrides a usage error (path missing, not a git worktree, not a
  registered linked worktree, or the primary worktree / canonical clone)
  or a "could not complete a check" result, and requires the path twice
  under `--force` as a typo guard. Removes ONLY the worktree — it never
  deletes the branch (that's the caller's job) and never runs
  `git worktree prune`. **Exit-code contract:** `0` removed; `1` refused —
  a check found live/unsaved work; `2` usage error, never overridden by
  `--force`; `3` a check could not be completed (unsupported git version,
  `find`/`git worktree list`/`git fetch`/`git rev-list` failed, or `/proc`
  was wholly unreadable) or the removal itself failed after every check
  passed — also never overridden by `--force`. Self-tested by
  `scripts/retire-worktree-test.sh`, including a real backgrounded process
  planted inside a fixture tree to exercise the `/proc` scan, and mutation
  checks that prove the find-failure and recent-write assertions actually
  exercise the script's own bytes.

- **`cleanup-merged-ticket.sh`** - Explicit cleanup of one merged PR's
  unchanged leftovers, including in sibling repositories that have no local
  retirement helper. Run this Kyomi script with an explicit target clone;
  it uses shared merged-PR verification and the conservative safety policy
  of `retire-worktree.sh`, without requiring its presence in the target.
  Preview is the default; `--apply` performs eligible mutations:

  ```bash
  scripts/cleanup-merged-ticket.sh KYO-853 \
    --repo-path /home/jason/repos/kyomi-connect --pr 22 \
    --protect-workspace /absolute/invoking/workspace \
    --protect-branch ticket-agent/kyo-853-c15bf0e4
  # Review preview, then repeat the same command with --apply.
  ```

  `--repo-path`, `--pr`, `--protect-workspace` and `--protect-branch` are
  required; `--remote` defaults to `origin`. Protection applies across
  repository boundaries; primary checkouts and default branches are always
  retained. Preview checks eligibility without deleting artifacts or writing
  reservations/rescues (Git fetch still refreshes metadata). Apply repeats PR
  verification and the exact-branch open-PR check under an atomically acquired
  per-ticket pickup reservation. Existing protocol reservations and held
  ticket-agent flock claims are retained, never expired or overridden.

  Requires clean, idle, unlocked linked trees at the exact PR head, no
  `STRANDED.md`, no recent file writes within 30 minutes outside `.git` and
  `target`, and no owned process with a readable cwd or open descriptor into
  the tree (readonly descriptors also conservatively block). Process checks
  are best effort: vanished or permission-denied per-process entries and
  individual descriptors are skipped; unreadable cwd never skips readable
  descriptors, and an unreadable descriptor never skips other descriptors.
  An inaccessible descriptor directory is skipped; unavailable `/proc` or
  other scan errors fail closed. This cannot prove that inaccessible
  processes have no writers; cleanup still uses clean status, recent writes,
  pickup reservations and immediate rechecks.
  Dirty/untracked files, symlinks among ignored files, and valuable ignored
  contents prevent cleanup. Only standard disposable `target/` output and
  ordinary ignored `docs/review-logs/*.md` are allowed. Before removal, review
  logs are copied and byte-verified under the target clone's shared Git
  directory, `merged-ticket-rescues/<TICKET>/pr-<N>-<unique>/`. The printed
  `RESCUED:` absolute path is a durable maintenance pointer. This helper does
  not append to canonical daily logs; maintenance can reconcile archives
  under the review-log lock with content deduplication, avoiding duplicate
  canonical entries. Archives survive linked-tree removal and partial failures.

  Effective fetch URLs must identify the verified GitHub repository, and every
  effective push URL must exactly equal that fetch URL. Redirects from
  `pushurl`, `insteadOf` or `pushInsteadOf` to other endpoints are refused
  before artifact deletion and checked again before each mutation.
  Apply rechecks tree safety and remote HEAD after rescue, removes worktrees
  with ordinary `git worktree remove`, deletes the local ref using an exact
  expected-SHA compare-and-delete, and deletes the remote ref only with an
  exact expected-SHA lease. It never forces worktree removal, resets checkouts,
  prunes trees or discards later commits. Refusals print retention reasons;
  a partially completed apply reports failure and preserves rescued logs and
  remaining evidence rather than rolling back other workers' changes.
  A local reservation coordinates one clone; it cannot lock other machines.
  Process/file checks have the same unavoidable final race as retirement.

  **Exit codes:** `0` eligible preview / applied / already absent; `1` retained
  safety finding or completion not verified; `2` usage; `3` incomplete checks
  or failed mutation. Requires Bash, Python 3, Git, gh and flock on Linux.
  Focused integration suite: `scripts/cleanup-merged-ticket-test.sh` (real
  temporary repositories; also covers the guard's completed classifications).

- **`mark-branch-stranded.sh`** - The writer side of the KYO-567 `stranded/`
  remote-branch tombstone above, and the answer to "what does *releasing* a
  ticket whose worker died after `git push` actually do?" It is
  deliberately NOT "open a PR" — see the script's own header for why that
  was investigated and rejected on evidence (both reproduction branches for
  KYO-534/KYO-463 contained only a mined-coding-standards commit, never the
  ticket's actual work, so a `Closes KYO-NNN` PR opened at release time
  would hand `/merge-sweeper` a green PR that marks a real bug Done — a
  silent false completion). Instead it renames `<branch>` to
  `stranded/<branch>` on the remote: verifies the new ref exists and points
  at the same sha *before* deleting the original (never destroys before the
  copy is confirmed — any failed step aborts leaving the original ref
  exactly as it was), and does the symmetric local rename when the branch
  isn't checked out anywhere. Usage:
  `scripts/mark-branch-stranded.sh <TICKET> --branch <name> [--remote <name>] [--note <text>]`
  — `TICKET` accepts `KYO-567`, `kyo-567`, or `567`; `--branch` is required;
  `--remote` defaults to `origin`; `--note` is optional free text folded
  into the printed summary. Refuses branch `main`; refuses any branch that
  has a PR in any state (matched via `gh pr list --head <branch>` — that
  branch belongs to `/merge-sweeper`, not this script); is idempotent on a
  branch already under `stranded/` or on a retry after a prior run already
  completed; and if the local branch is checked out in some *other*
  worktree, refuses unless that worktree already carries its own valid
  `STRANDED.md` for the same ticket (printing the exact
  `mark-worktree-stranded.sh` command to run first) — composing the two
  tombstone mechanisms rather than leaving a local claim unexplained.
  **Exit-code contract:** `0` tombstoned (or already tombstoned — this
  script is idempotent); `1` error (main, has a PR, worktree checkout
  lacks a tombstone, branch missing on the remote, any git/gh step failed,
  or a post-push verification mismatch); `2` usage error. Self-tested by
  `scripts/mark-branch-stranded-test.sh`, including the happy path against
  a throwaway bare remote, both PR and worktree-tombstone refusals, both
  idempotency shapes, and — the load-bearing case — that a failed push
  (forced via a pre-existing conflicting `stranded/` ref) leaves the
  original remote ref completely untouched.

- **`preflight-clippy.sh`** - Runs `.github/workflows/ci.yml`'s three
  `cargo clippy` passes locally with byte-identical flags (KYO-629), so a
  lint hiding inside a `#[cfg(test)]` module — invisible to the pre-PR gate
  the `/backlog-fast` and `/backlog` skills document, which only approximates
  CI's first pass — is caught before CI runs instead of after (confirmed
  instance: PR #480, three `clippy::cloned_ref_to_slice_refs` errors CI
  caught that the documented gate had passed clean over). Also runs CI's
  "Ensure kyomi-ui/dist/ exists for RustEmbed" `mkdir -p` first; deliberately
  does **not** run CI's "Strip local-dev mold linker config" step, since that
  exists only to work around GitHub's runners not having mold, and mold is
  wanted locally. Usage: `scripts/preflight-clippy.sh [-p <crate>]...
  [--help]` — `-p <crate>` (repeatable) narrows passes 1 and 2 to the given
  crates instead of the full workspace, carrying every other flag over
  unchanged; pass 3 (kyomi-ui, wasm32) still runs when `kyomi-ui` is among
  the narrowed crates or when `-p` is omitted, and is otherwise skipped with
  an explicit note in the summary. Runs all three passes even after an
  earlier one fails, so one cold run surfaces every problem instead of just
  the first.

  **`-p` narrowing derives, and adds, a `--features` flag (KYO-723).** A bare
  `-p kyomi-ui` builds a smaller dependency graph than CI's
  `--workspace --exclude kyomi-desktop` passes do, so it misses feature
  unification `apps/server`'s own dependency on `kyomi-ui` would otherwise
  trigger (its `ssr` feature, and `slack` via `apps/server`'s own default
  features) — without correcting for that, `-p kyomi-ui` used to report
  `credential_status_indicates_connected`
  (`crates/kyomi-ui/src/pages/settings/datasources.rs`) as `dead_code`, a
  false positive CI never produces. This script now runs
  `cargo metadata --locked --format-version 1` once per narrowed invocation,
  reads each named crate's unified feature set straight from
  `.resolve.nodes[].features`, and passes it to passes 1 and 2 as
  `--features <crate>/<feature>,...` (sorted, comma-joined, empty when a
  crate resolves to `default` alone) — never a hand-maintained per-crate
  table, so it cannot drift from `ci.yml`'s own resolution the way a second,
  manually-updated list would. Requires `jq`, only when `-p` is given; the
  unnarrowed run stays exactly as before, `jq`-free. **Exit-code contract:**
  `0` every pass that ran was clean; `1` at least one pass reported lints;
  `2` usage error; `3` a pass could not be run at all —
  `wasm32-unknown-unknown` not installed, or (with `-p`) the unified feature
  set could not be derived (`jq` missing, `cargo metadata` failed, or a
  named crate has no unique match in its output) — deliberately never
  reported as `0`, checked ahead of `1` the same way
  `check-ticket-in-flight.sh` checks its FAILURES ahead of its HITS.
  Self-tested by `scripts/preflight-clippy-test.sh`, which stubs `cargo` and
  `rustup` to pin the exact argv this script emits (no Rust toolchain
  needed — though the `-p` feature-derivation tests do need the real `jq`
  binary, which is not stubbed) and, most importantly, parses the three
  `run: cargo clippy` lines back out of `.github/workflows/ci.yml` itself
  and diffs them against what this script runs, so the two cannot silently
  drift apart again.

## Directory Structure

```
scripts/
└── dev/          # Development environment scripts
    └── dangerous/    # Risky dev operations (data loss, resets)

## Development Scripts (`scripts/dev/`)

All dev scripts use `.env` and target:
- PostgreSQL: localhost:5433
- Redis: localhost:6380
- Backend: localhost:8002
- Frontend: localhost:5173

### Service Management
- **`start.sh`** - Start all dev services (PostgreSQL, Redis, backend, frontend)
- **`stop.sh`** - Stop all dev services
- **`restart.sh`** - Restart all dev services
- **`start-backend.sh`** - Start just the backend API
- **`start-frontend.sh`** - Start just the frontend dev server
- **`start-services.sh`** - Start just PostgreSQL + Redis containers
- **`stop-services.sh`** - Stop PostgreSQL + Redis containers
- **`restart-backend.sh`** - Restart backend API
- **`restart-frontend.sh`** - Restart frontend dev server

### Database Management
- **`setup-database.sh`** - Initialize database schema
- **`migrate-database.sh`** - Run database migrations

### Utilities
- **`populate-cache.sh`** - Populate BigQuery cache in dev database
- **`build-frontend.sh`** - Build frontend in dev mode

### Dangerous Operations (`scripts/dev/dangerous/`)
⚠️ **These can cause data loss or major changes**
- **`reset-database.sh`** - Wipe and rebuild database (ALL DATA LOST!)
- **`reset-tours.sh`** - Reset UI tours for all users
- **`export-beta-signups.sh`** - Export beta signup emails

## Quick Start

### Development

```bash
# Start everything
./scripts/dev/start.sh

# Or start services individually
./scripts/dev/start-services.sh  # PostgreSQL + Redis
./scripts/dev/start-backend.sh   # Backend API
./scripts/dev/start-frontend.sh  # Frontend dev server

# Setup database (first time)
./scripts/dev/setup-database.sh

# Stop everything
./scripts/dev/stop.sh
```

## Key Principles

1. **Every script is environment-specific** — no ambiguity about which database/services they target
2. **Dev scripts run on host** — use `.env`, connect to localhost:5433 (PostgreSQL), localhost:6380 (Redis)

Update any automation or documentation that references old paths.

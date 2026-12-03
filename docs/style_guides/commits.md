# Commit Message Style Guide

**Scope.** Every commit on this repository; read before writing a commit message. The subject is what `git log --oneline`, the changelog, and a reviewer scanning a branch see, so it carries the whole change on its own. The body is what the next person to touch the code reads to learn why it is the way it is, long after the pull request and its review are gone. A rule names its source or says "project rule".

## Subject

### CM1 MUST write the subject as `type(scope): summary`

Conventional Commits 1.0. Types: `feat`, `fix` (required by the spec), `build`, `ci`, `docs`, `perf`, `refactor`, `test` (Angular), `chore`, `style`, `revert`. Project rule for `scope`: the directory name of each crate touched, or `crate/module`, comma-separated without spaces; `deps` for a dependency bump. A breaking change carries `!` before the colon, and the body says what breaks; a change that makes an existing configuration file invalid or changes its meaning is breaking (project rule).

**Do.** `fix(sqlite-storage): saturate the page limit`, `refactor(bpa,proto)!: rename the routing agent types after their module`

**Don't.** `Fix sqlite bug`, `fix(sqlite storage): …`, `fix(sqlite-storage): Saturated the page limit.`

**Check.** `` git log -1 --format=%s | grep -qE '^(feat|fix|perf|refactor|test|docs|build|ci|chore|style|revert)(\([a-z0-9/,-]+\))?!?: [a-z`]' ``

### CM2 MUST write the summary as one imperative phrase of at most 72 characters, lowercase after the colon, with no full stop

The imperative mood is git's and the kernel's rule; lowercase after the prefix and no full stop are git's and Angular's, with an identifier that is spelt with capitals keeping them (`refs: HEAD is also treated as a ref`). Fifty characters is git's soft limit and fits `git log --oneline` beside its hash in 80 columns; stay near it. The 72-character cap is a project rule; the kernel's is 75.

**Check.** `git log -1 --format=%s | awk 'length > 72'` prints nothing.

<!-- CM3 retired: withdrawn in review -->

### CM4 MUST make one change per commit; a subject that needs "and" to join two unrelated effects is two commits

`git bisect`, `git revert`, and the changelog work per commit (kernel SubmittingPatches). A body that grows long is the kernel's sign that the commit wants splitting.

### CM7 MUST use the names the code and the RFCs use; every noun in the subject is greppable in the diff or the spec

Project rule. `ForwardPending`, `BPSec`, `Bundle Age block`, not a paraphrase; if the code has no name for the thing, name the code it changes. Rust things take Rust's terms and verbs (code guide C67).

**Do.** `fix(bpa): reset ForwardAckPending bundles when a peer unregisters`

**Don't.** `fix(bpa): clear stuck transfers on peer loss`

## Body

### CM5 MUST write the body as the problem in the present tense, then the change and its reason in the imperative, wrapped at 72 columns

git and kernel SubmittingPatches. One blank line after the subject (Conventional Commits). The first paragraph states what is wrong with the code as it stands, in the present tense and without `Currently`: the status quo is the code without this change. The rest gives the change as an order to the codebase (`make`, `drop`, `rewrite`), why the result is better, an alternative considered and rejected, a review concern and how it was resolved, the user-visible impact of a fix, the measurement behind a number, and the cost behind a trade-off. What the diff shows on its own, the files touched and the lines moved, stays out. A subject that carries the whole reason needs no body. Seventy-two columns is git's wrap; the kernel's is 75.

**Do.** `The parser accepts a block length above the payload size and reads past the buffer. Compare the length in u64 before the cast, and reject the block when it exceeds the remaining input.`

**Don't.** `This commit updates the parser.`, `Currently the parser…`, `- updated parser.rs`, `- fixed tests`

**Check.** `git log -1 --format=%b | grep -nE '^(This (commit|patch|PR|change)|I |We |Currently)\b'` prints nothing.

### CM8 MUST write a message that stands on its own: summarise a discussion, review, or issue in the body rather than point to it

git and kernel SubmittingPatches: the explanation is understandable without external resources, and a resubmission carries its complete description rather than a pointer to an earlier version. A pull request, a review thread, a branch, and an issue are not in the history; what they decided and why goes into the body in the message's own words. A `Fixes #n` trailer (CM6) follows that summary and never replaces it.

**Don't.** `See the discussion on the PR.`, `As agreed in review.`, `Same as the previous version with the nits fixed.`, `Supersedes the earlier branch.`

**Check.** `git log -1 --format=%B | grep -nE '\b(PR|pull request|review thread|previous version|earlier (branch|version)|see (the )?discussion)\b'` prints nothing.

### CM9 MUST refer to another commit by abbreviated hash, subject, and date, as `git show -s --pretty=reference` prints it

git SubmittingPatches; the kernel asks for at least twelve hex digits and the subject. A hash alone tells the reader nothing without a checkout; the subject tells them whether to look.

**Do.** `Commit 3f2c1a9 (fix(sqlite-storage): saturate the page limit, 2026-02-11) left the offset unsaturated.`

**Don't.** `Commit 3f2c1a9 left the offset unsaturated.`, `the fix from last week`

## Trailers

### CM6 MUST end with the trailers the change needs: `Signed-off-by` from each author and the committer, `Co-Authored-By` for every other author, `Fixes #n` for an issue it closes

Developer Certificate of Origin 1.1, required on every commit; the committer's line goes last. An agent that wrote part of the change is an author. `Co-Authored-By` is this repository's spelling of GitHub's trailer. `Fixes #n` is GitHub's closing keyword, not the kernel's `Fixes:` SHA tag. One blank line between the body and the trailers (Conventional Commits).

**Check.** `git log -1 --format=%B | grep -E '^(Signed-off-by|Co-Authored-By|Fixes #)'`

## Checklist

- [ ] Does the subject match `type(scope): summary`, with `!` if the change breaks an API or a configuration file? (CM1)
- [ ] Is the summary one imperative phrase of at most 72 characters, lowercase, with no full stop? (CM2)
- [ ] Is every noun in the subject a name from the code or the RFC? (CM7)
- [ ] Is this one change? (CM4)
- [ ] Does the body state the problem in the present tense and the change and its reason in the imperative, with nothing the diff already shows? (CM5)
- [ ] Does the message stand without the pull request, the review, or a link? (CM8)
- [ ] Is every commit it mentions given by hash, subject, and date? (CM9)
- [ ] Are the trailers present? (CM6)

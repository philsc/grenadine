# TODO

## Comment-only reviews land in "Waiting for reviewers"

A PR of mine whose only reviews are comments (no approval, no changes
requested) should be in "Returned to you". It shows up in "Waiting for
reviewers" instead. In BungeeSC/grenadine-test, #3 (`inbox-returned-commented`)
and #21 (`comments`) are affected.

GitHub search can't express what we need here:

- `review:none` matches PRs whose only reviews are comments, so these PRs
  land in "Waiting for reviewers".
- So `(-review:approved -review:none)` in the "Returned to you" filter only
  ever matches PRs with changes requested.
- `review:commented` and `reviewed-by:*` match nothing.
- `reviewed-by:` and `commenter:` only take a specific username.
- `comments:>0` misses reviews that have only a body and no inline comments.

Possible fixes:

- Fetch each search hit's `latestReviews` (author and state) and filter the
  inbox results in grenadine. Ignore the PR author's own reviews: replying
  to a comment creates a COMMENTED review. `validate_inboxes` would need
  updating too.
- Or accept GitHub's behavior. Simplify the "Returned to you" filter to
  `review:changes_requested` and change the test repo's expectations.

## Devin's ACU totals may be session-wide

Check against a real two-turn `devin acp` run whether
`cognition.ai/totalAcuCost`, and `agent_stopped`'s `acuCost`, which a
turn's cost comes from, are per-process or session-wide totals.
`TurnSink` bills from 0 each turn, so a session-wide total would bill
earlier turns again after `session/load`.

## Antigravity gives an MCP tool call three minutes

`agy acp` (1.5.23) cancels an MCP tool call after 3 minutes and tells the
agent it timed out. A `timeout` on the session's MCP server entry doesn't
change that. `wait_for_terminal` is capped below it, but the tools that
wait for the user, like `update_prs` asking before a push or `handoff`,
fail for the agent when the answer takes longer. Devin has the same limit
at 2 minutes. Such a tool could answer "still waiting, call again" before
the limit and take the user's answer on the next call.

## Antigravity isn't kept up to date

Grenadine runs `claude update` every few hours, since Claude Code doesn't
update itself in print mode. Whether `agy acp` updates itself isn't known;
`agy update` exists. `agy` needs a version that has `agy acp`.

## Antigravity's plan limits aren't shown

An Antigravity session's cost is the tokens its prompts took. The account
has a weekly and a five-hour limit per model group instead of a bill;
`agy usage --json` reports what's left of each.

## Codex isn't kept up to date, and its plan limits aren't shown

Grenadine runs whatever `codex` is installed. Whether `codex app-server`
updates itself isn't known; only the terminal UI is known to look for
updates. A session's cost is the tokens it took, but a ChatGPT plan has a
five-hour and a weekly limit instead of a bill. The app-server's
`account/rateLimits/read` reports what's left of each.

## Codex's non-blocking questions show as text

Besides the questions that wait for an answer, Codex can ask some without
waiting: the `questions` of an `agentMessage`. They show up as the message's
text, and the user can only answer in a prompt.

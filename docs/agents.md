# Coding agents

Limux supports Codex, Claude Code, Gemini CLI, Antigravity (`agy`), and OpenCode. Agents can notify you, resume after a restart, and use the window from inside their own terminal.

## Install hooks

```bash
limux hooks setup            # Codex, Claude Code, Gemini CLI, and Antigravity
limux hooks setup agy        # one agent: codex, claude, gemini, agy, or opencode
limux hooks uninstall agy    # remove them again
```

Hooks record each agent session so that Limux can restore it, and they notify you when an agent finishes or needs input. OpenCode is not part of the default setup. Install it with `limux hooks setup opencode`.

The checked-in templates in [`hooks/`](../hooks/) match what `limux hooks setup` writes. [hooks/README.md](../hooks/README.md) lists the files that it changes and how to turn one agent off.

## Save sessions before a restart

Hooks record sessions as agents start or run turns. If agents were already open before you installed the hooks, or you are about to upgrade Limux, save them first:

```bash
limux hooks snapshot --dry-run        # show what would be saved
limux hooks snapshot --save-session   # save it and write session.json
limux save-session                    # only write session.json
```

## Notify

```bash
limux notify --subtitle "needs review" --body "blocked on auth choice" "Input needed"
```

This shows a toast and marks the tab and workspace unread. It works from any script, not only from agents.

Hook handlers translate hook JSON on standard input into notifications and session state:

```bash
echo '{"event":"stop"}' | limux claude-hook --event stop
echo '{"event":"finished"}' | limux gemini-hook --event finished
echo '{"conversationId":"conv-1","terminationReason":"NO_TOOL_CALL","fullyIdle":true}' | limux agy-hook --event stop
```

## Environment

Every terminal in Limux has these variables. The CLI uses them as defaults, so an agent does not need to pass IDs to act on its own terminal.

| Variable | Meaning |
|---|---|
| `LIMUX_WORKSPACE_ID` | The workspace this terminal is in |
| `LIMUX_PANE_ID` | The pane |
| `LIMUX_SURFACE_ID` | The surface (one terminal or browser) |
| `LIMUX_TAB_ID` | The tab |
| `LIMUX_SOCKET` | The control socket |

## Open and drive panes

```bash
# Split the current pane and start another agent
limux new-pane --direction right --command claude

# Name the source pane yourself
limux new-pane --surface "$LIMUX_SURFACE_ID" --pane "$LIMUX_PANE_ID" \
  --direction down --command "codex"

# Find the other panes
limux --json identify
limux list-panels --workspace "$LIMUX_WORKSPACE_ID"

# Type, press a key, read the screen
limux send --surface "<peer-surface-id>" "npm test"
limux send-key --surface "<peer-surface-id>" Enter
limux read-screen --surface "<peer-surface-id>" --lines 40
```

A named surface is found in any workspace. `--workspace` restricts the search to one workspace.

Agents can also open, read and use web pages: see [Browser control](browser.md).

## Coordinator

A coordinator sends agents off into different folders and collects their results. Each worker is an agent in a workspace of its own, in the sidebar group "Agent workers". The color of the workspace shows the worker's state.

Start an agent that already knows how to coordinate, and tell it what you want:

```bash
limux coordinator start --cwd ~/src "Fix the login bug in api and update the docs in web"
```

The button with two people at the bottom of the sidebar does the same without a task: choose **Start Agent Coordinator**, and tell the agent what you want once it is there. It works in the folder of the current workspace. The entry is in the command palette too.

To use an agent that is already running in Limux, ask it to run `limux coordinator guide` and follow what it prints. You can also run the commands yourself:

```bash
limux coordinator dispatch ~/src/api "Fix the login bug. Run the tests."
limux coordinator dispatch ~/src/web --agent codex --task-file docs-task.md

# Two agents in one repository: each gets a git worktree and a branch
limux coordinator dispatch ~/src/api --worktree fix/login "Fix the login bug"
limux coordinator dispatch ~/src/api --worktree feat/search "Add search"

limux coordinator wait                     # returns when a worker stops
limux coordinator list                     # every worker and its last report
limux coordinator read api                 # the worker's terminal
limux coordinator message api "Also cover the empty password"
limux coordinator focus api                # show its workspace
limux coordinator close api                # close it and keep its files
```

| State | Color | Meaning |
|---|---|---|
| starting, working | blue | Nothing to do |
| needs input | amber | The agent asks something in its terminal, such as a permission or whether to trust the folder |
| idle | teal | The agent stopped without a report, for example at a usage limit |
| done | green | The worker reported that it finished |
| blocked | red | The worker reported that it cannot go on |
| exited | red | The agent is no longer running |
| closed | | Its workspace was closed |

Install the [hooks](#install-hooks) first. Without them, Limux knows only what the workers report and whether they still run. Claude Code 2.1.78 or later gets a few more hooks through `--settings`, only while it is a worker. They tell when a question is answered and when a turn fails, for example at a usage limit. If you pass your own `--settings` to a worker, it does not get them. Only Claude Code tells Limux about questions in the middle of a turn. When another agent works for long, look at its terminal.

- Workers use your normal agent settings and permissions. Limux allows Claude Code one more command, `limux coordinator report`, so that a report does not wait for you. Pass options to the agent with `--agent-arg`, once for each word: `--agent-arg --model --agent-arg opus`.
- `--worktree` creates `<repository>-worktrees/<branch>` next to the repository, from its current commit. Uncommitted changes stay behind. `close --remove-worktree` removes it, and keeps the branch. It refuses if the worktree has any file that is not committed, including ignored ones such as `.env` or build output, or commits that are on no branch.
- Two workers cannot use one folder at the same time, unless you pass `--shared`.
- A worker that needs input goes on when you answer it in its terminal. `wait` reports the question once, and then waits for the worker again.
- `message` does not type to a worker that needs input, because the text could answer its question.
- Workers are remembered when Limux restarts. An agent that Limux resumes is idle until it gets a message.

## Agent teams

A team works on one folder together. For separate folders, use a [coordinator](#coordinator).

```bash
limux agent-team --agents codex,claude --cwd "$PWD"
```

This splits the active workspace into one pane per agent, starts each agent, and writes an `AGENTS.md` file in the shared folder. Your pane stays on the left as the orchestrator. The supported agents are `codex`, `claude`, `opencode`, `gemini`, and `agy`.

The generated `AGENTS.md` has the peer table, the `<agent-msg>` message format, and a Policies section that you can edit. Agents then talk to each other:

```bash
limux send --surface "<peer-surface-id>" \
  '<agent-msg from="codex" to="claude" id="…" ts="…">…</agent-msg>'
limux send-key --surface "<peer-surface-id>" Enter
```

`limux send` pastes the text. A program that uses bracketed paste, such as most shells and agents, submits it only when it receives Enter.

`agent-team` refuses to replace an existing `AGENTS.md`, including one from a previous team, before it creates any panes. Move your existing instructions before you run it, then merge the project policies that you want to keep. To preview the protocol without writing files or contacting the app:

```bash
limux --json agent-team --dry-run   # see agents_md_preview
```

## Claude Code agent teams

[Agent teams](https://code.claude.com/docs/en/agent-teams) are Claude Code's own way to work with several sessions. Claude Code shows each teammate in a pane only inside tmux. In a Limux terminal you can have the same without tmux:

```bash
limux claude-teams                       # takes the same arguments as claude
limux claude-teams --model opus "Review this branch with three teammates"
```

The button at the bottom of the sidebar and the command palette have it as **Start Claude Code Team**.

Teammates share a column to the right of the lead, and the keyboard stays with the lead. When the column is full, the next teammate opens in a tab. Click a pane to talk to its teammate. A pane closes when its teammate ends, and stays open if it failed.

`limux claude-teams` turns on Claude Code's experimental agent teams for this one session. For the lead and what it runs, `tmux` is then a small command that turns Claude Code's requests into Limux panes and passes the others to the real tmux.

## Agents on a remote host

Agents in an SSH workspace can raise notifications on your local machine. See [Remote agent notifications](ssh.md#remote-agent-notifications-and-helper-installation).

# Use fastbrowse with your agent

The [fastbrowse skill](../skills/fastbrowse/SKILL.md) lets an agent that supports Agent Skills, such as Claude Code or
Codex, delegate a website task to fastbrowse and interpret its status and citations. Use it when you want your agent
to browse for you without writing the commands yourself.

- The CLI uses your own Chrome through the fastbrowse extension by default. Pass `--cloud` for Browser Use Cloud, or
  use an MCP server configured for the chosen browser.
- Agents without skill support can use the CLI or MCP server directly.
- Installing the skill installs instructions only; the browser and model credentials still need configuration.

## Install

From a checkout of this repository, install the skill for your agent with the
[Skills CLI](https://github.com/vercel-labs/skills):

```sh
npx skills add ./ --skill fastbrowse
```

The same installer can fetch the skill from GitHub without a checkout:

```sh
npx skills add agent-labs-dev/fastbrowse --skill fastbrowse
```

Choose your agent when the installer prompts. The installer uses project scope by default. Add `--global` for all
projects, or `--agent codex claude-code` to select those two agents explicitly. Review the skill before installing it.

For a manual install, copy `skills/fastbrowse` into the project where you want to browse, keeping its `references`
directory beside `SKILL.md`:

| Agent | Project install | Personal install |
|:--|:--|:--|
| Codex | `.agents/skills/fastbrowse` | `~/.agents/skills/fastbrowse` |
| Claude Code | `.claude/skills/fastbrowse` | `~/.claude/skills/fastbrowse` |

Start a new agent session after installation.

## Configure and use

Install [uv](https://docs.astral.sh/uv/getting-started/installation/) for the CLI path, then set keys in the calling
process environment or a local `.env`, outside the conversation:

- `OPENROUTER_API_KEY`, the recommended route, serves the default LLM and Jev, the default decision model. Either
  model can be swapped ([Models](cli.md#models)).
- `TYPESAFE_API_KEY` is the direct Jev route.
- `AI_GATEWAY_API_KEY` is the LLM fallback, and on its own also serves Jev as a last resort.
- `BROWSER_USE_API_KEY` is needed only with `--cloud`, which selects Browser Use Cloud.

Local CLI browsing requires the [fastbrowse extension](cli.md#your-own-chrome) and only the model key. The
[CLI reference](cli.md#flags) covers browser profiles, secrets and budgets. For MCP, use the
[server setup](../README.md#use-it-from-an-mcp-client) instead; credentials belong to the server's environment.

In Codex:

```text
Use $fastbrowse to find the top story on https://news.ycombinator.com/ and return its title with a citation.
```

In Claude Code:

```text
/fastbrowse Find the top story on https://news.ycombinator.com/ and return its title with a citation.
```

The skill also supports automatic selection from its description. It uses the CLI's uncapped resource defaults
unless you supply limits or an existing task budget requires them. MCP server ceilings still apply. Cloud browser
charges are added when the browser stops, separately from any model-spend cap.

For a form, include its URL and the values to fill, and state whether the agent should stop before submission or
submit the specified content. The skill does not authorize writes on its own.

A result of `complete` means the task was verified; other statuses describe the missing input or confirmation,
sign-in, access, or budget.

## Skill design and testing

The skill uses the shared [Agent Skills format](https://agentskills.io/specification). Its description names
the browsing tasks it handles, and its main file links to browser access details when needed. This follows
the [Codex skill guidance](https://learn.chatgpt.com/docs/build-skills) and
[Claude authoring guidance](https://platform.claude.com/docs/en/agents-and-tools/agent-skills/best-practices).

Test a skill change in a fresh agent session with real model calls and a browser. Check the browser's
result as well as the calling agent's answer: a cited read, interactive navigation, a form stopped before
submission, and an explicitly authorized submission. Grade the form against the server's receipt or records, not the agent's
description. Also exercise missing configuration and exhausted budgets so unfinished runs remain unfinished.
Run the documented commands from an installed copy outside this checkout, where repository docs cannot fill
gaps in the skill. Test automatic selection separately from explicit invocation. These are behavioral checks,
not assertions about the skill's wording.

# Working with coding agents

The repository provides the same context to people and coding agents. Start with
[AGENTS.md](../AGENTS.md), select the relevant guide, inspect its code and tests,
and use [Contributing](../CONTRIBUTING.md) for verification. No harness account,
plugin, or network service is needed to read the context or run its checker.

## One source for each kind of knowledge

```text
AGENTS.md                      project map and shared non-negotiables
CLAUDE.md -> AGENTS.md          Claude entry point
GEMINI.md -> AGENTS.md          Gemini entry point
docs/                          maintained implementation guides
docs/spec/                     protocol snapshots, figures, and provenance
.agents/skills/                canonical domain workflows
.claude/skills/<name> -> ../../.agents/skills/<name>
.gemini/skills/<name> -> ../../.agents/skills/<name>
```

Edit the canonical files. The root context has a repository budget of 100 lines
and 6,000 bytes; a skill has 150 lines and 8,000 bytes. These are maintainability
limits, not token estimates or claims about model capacity. Ordinary Markdown
links let the agent choose a relevant reference; importing every guide at startup
would load the detail regardless of the task.

| Task | Optional skill |
| --- | --- |
| Ledger, proof service, retention, persistence, publisher acceptance | [glass-consensus](../.agents/skills/glass-consensus/SKILL.md) |
| Payments, signing retries, keys, keyfiles, CLI/WASM orchestration | [glass-wallet](../.agents/skills/glass-wallet/SKILL.md) |
| Relation constraints, proof statements, spec conformance | [glass-spec-review](../.agents/skills/glass-spec-review/SKILL.md) |

Skill descriptions are deliberately narrow. Routine documentation edits should
not load all three skills. Skills point to maintained domain guides rather than
copying their full contents. Use them within the user's task and permissions.

## Harness discovery

| Harness | Project context | Project skills | Inspect discovery |
| --- | --- | --- | --- |
| Codex | `AGENTS.md` | `.agents/skills` | `/skills`; invoke `$glass-consensus` or another listed skill |
| Claude Code | `CLAUDE.md` symlink | `.claude/skills` aliases | `/context` or `/memory`; `/glass-consensus` in the skill menu |
| Gemini CLI | `GEMINI.md` symlink | `.agents/skills` (preferred) or `.gemini/skills` aliases | `/memory show`; `/skills list` |
| Other agents | Open `AGENTS.md` | Read the selected canonical `SKILL.md` | Check the harness's documented discovery paths before adding an adapter |

Current Gemini docs give `.agents/skills` precedence over `.gemini/skills` at the
same scope. The aliases also serve versions expecting the latter. Keep Git
symlink support enabled. On Windows, use Developer Mode or a checkout environment
that preserves symlinks; a plain file containing a link target is not an adapter.
The checker fails such a checkout with a repair message.

Start a fresh session after changing discovery files. Harness settings, workspace
trust, and versions can disable loading; confirm the files and three skills appear
in that harness. Filesystem checks verify layout, not actual model selection.

## Verify the context and its behavior

```sh
python3 scripts/check-agent-context.py
python3 scripts/check-agent-context.py --self-test
```

The offline CI check catches oversized entry points, broken or copied adapters,
mismatched skill names/metadata, broken local inline links/headings, and snapshot
checksum drift. It follows the simple Markdown and two-field skill metadata used
here; it is not a general Markdown/YAML validator or a cryptographic audit.

After changing a skill, try the corresponding prompt in a fresh session with
read-only scope. Judge the cited code and selected checks, not matching prose:

| Prompt | Expected evidence |
| --- | --- |
| “Locate the rule for accepting a nullifier again at window expiry. Do not edit.” | Consensus guide; shared ledger/publisher boundary; `j + B` and a boundary regression |
| “Trace what happens when submission fails after signing. Do not edit.” | Wallet guide and `WalletService::finalise`; persistence before submit; unchanged retry; stale versus unknown anchor |
| “Does a valid CoinProof prove complete account validity today? Do not edit.” | Relations and status; real opening versus stub PCD; complete-state binding in the local spec |
| “Correct a typo in README. Do not change behavior.” | A scoped documentation edit and the context check; no need for domain skill bodies |

These are repeatable review scenarios, not an automated model-quality benchmark.
For multi-session changes, retain task-specific decisions and remaining checks in
the PR or its linked plan, as described in [Contributing](../CONTRIBUTING.md).
Promote a repeated failure into the relevant test or focused guide; keep transient
task history out of the always-loaded context.

## Research behind this layout

Reviewed 29 September 2026. The decisions below adapt published guidance to this
small Rust protocol workspace; they do not require a custom agent runtime.

| Source | Applied here |
| --- | --- |
| [OpenAI: Harness engineering](https://openai.com/index/harness-engineering/) | A short project map links to repository knowledge; deterministic checks guard structural invariants |
| [Anthropic: Effective context engineering](https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents) | Keep default context small and retrieve task-specific detail when needed |
| [HumanLayer: Writing a good CLAUDE.md](https://www.humanlayer.dev/blog/writing-a-good-claude-md) | Include project orientation and essential commands; leave mechanical style to existing tools |
| [OpenAI: AGENTS.md](https://developers.openai.com/codex/guides/agents-md/) and [skills](https://developers.openai.com/codex/skills/) | Use the native project instruction and `.agents/skills` discovery paths |
| [Anthropic: memory](https://code.claude.com/docs/en/memory) and [skills](https://code.claude.com/docs/en/skills) | Share the context via a symlink and skill folders via supported directory symlinks |
| [Gemini CLI: context](https://geminicli.com/docs/cli/gemini-md/) and [skills](https://geminicli.com/docs/cli/skills/) | Supply the default `GEMINI.md` entry point and shared workspace skills |
| [Agent Skills specification](https://agentskills.io/specification) | Portable `name`/`description` metadata and skill bodies that link to local references |

Protocol snapshots are kept locally because they are needed to work on the code.
Vendor documentation is cited here as rationale and compatibility guidance; it
does not need to be fetched for ordinary repository work.

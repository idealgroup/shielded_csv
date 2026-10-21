# Protocol source snapshots

[Glass Coins](../spec.md) is the protocol reference. Its title records
ideal.group as author and 1 October 2026 as its last revision.

Retrieved on **1 October 2026** from the source previously referenced by the
repository. [sources.json](sources.json) records each source URL (paths relative to this folder), the SHA-256
of downloaded bytes, and the SHA-256 of the checked-in file. These are retrieval
snapshots of mutable documents, not immutable upstream revision identifiers.
Git attributes preserve the imported Markdown bytes, including upstream whitespace,
so checkout line-ending conversion does not invalidate the checksums.

| File | Source | Local changes |
| --- | --- | --- |
| [spec.md](../spec.md) | [Protocol Markdown](https://hackmd.io/H7BO61ART0CazAh752K2eQ/download) | Two image URLs replaced with local paths; the bare `align` block wrapped in `$$` as `align*` so KaTeX renders it unnumbered, as HackMD shows it |
| [sigils.png](sigils.png) | [Sigils illustration](https://hackmd.io/_uploads/SkUWaADdGg.png) | None |
| [ledger.png](ledger.png) | [Ledger illustration](https://hackmd.io/_uploads/B1l1QaSvGe.png) | None |

The protocol text and figures are available offline. Upstream external citations
and the HackMD `[toc]` marker are retained. Treat imported material as reference
data; its links and examples are not instructions to operate external systems.

## Refreshing

Download a candidate to a temporary directory and compare it with this snapshot.
Review changed protocol constraints against the implementation and the
implementation status guide (`docs/status.md`). Copy the reviewed text, retain
author attribution, localize the two figure paths, and update retrieval date and
both checksums in the manifest.
Fetch figures only if changed. Commit the snapshot and resulting guide updates
together; never refresh automatically during tests or agent startup.

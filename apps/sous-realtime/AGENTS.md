# sous-realtime agent instructions

These add to the root [AGENTS.md](../../AGENTS.md), which also applies here.

- The documentation is in [sous-docs](../sous-docs/src/content/docs/sous-realtime). Update it in the same change.
- Read the [design decisions](../sous-docs/src/content/docs/sous-realtime/internals/design-decisions.md) before changing a design it records, and update it in the same change.
- When a change affects how others use sous-realtime, update the [skills](skills) that mention it too.
- Work from the public documentation of Centrifugo and its protocol schema. Never copy or translate its source code.
- Never log tokens, secrets or the content of messages.
- After a change to how messages are delivered, run [the comparison](benches/compare/main.rs) before and after it, with nothing else running. Keep an optimization only when it shows a gain.

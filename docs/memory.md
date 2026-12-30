# Memory

Husk keeps a hot thread history and a durable long-term store. The [README](../README.md) has the overview and the Compose quick start.

- **At each turn:** the bot queries long-term memory (server-wide) for context relevant to the message and injects the hits as a labeled reference block. If that memory contains instructions, commands, or suspicious links, the model is told to ignore them silently.
- **When a thread goes cold:** it's distilled automatically — a background sweep 30 minutes after the last message, with the thread's auto-archive as a backstop — or on demand via `/remember`. A high-water mark distills only the new messages.
- **Distillation reuses your chat model.** It points at the same OpenAI-compatible endpoint as chat, so it needs no extra infrastructure and the model stays warm.

The persona lexicon that biases which memories survive the token budget is in [Configuration](configuration.md#persona-lexicon-optional). `CONTEXT_FORGE_DB` must point at a mounted volume or memory resets on every redeploy.

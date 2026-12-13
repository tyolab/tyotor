# Agent notifications in Tyotor

Tyotor flags a pane (attention dot + tab marker) and shows a desktop notification when an agent
finishes a turn or needs input. It listens on several channels, so any agent works:

| Channel | Where it comes from | Works under tmux? |
|---|---|---|
| `tyotor notify` (recommended) | an agent **hook** runs it; the pane is identified via `TYOTOR_SESSION` env | ✅ (goes over Tyotor's local socket, not the terminal) |
| OSC 9 / OSC 777 `notify` / OSC 99 | agents that emit terminal notifications (iTerm2 / Ghostty / Kitty style) | only if the agent wraps it in tmux passthrough |
| Bell (BEL) | `terminal_bell` style notifications | ✅ (tmux forwards bells) |

A "turn finished" event (Claude `Stop`, Codex `agent-turn-complete`) also marks the agent **idle**
right away, which makes **watch rooms** react faster for agents without a status file.

## Claude Code

Add to `~/.claude/settings.json` (merge with existing hooks; they're harmless outside Tyotor,
since `tyotor notify` exits quietly when `TYOTOR_SESSION` is unset):

```json
{
  "hooks": {
    "Notification": [{ "hooks": [{ "type": "command", "command": "tyotor notify" }] }],
    "Stop":         [{ "hooks": [{ "type": "command", "command": "tyotor notify" }] }]
  }
}
```

Hooks send JSON on stdin, so Tyotor shows the hook's `message` and uses `hook_event_name` as the kind.

## Codex

`~/.codex/config.toml`:

```toml
notify = ["tyotor", "notify"]
```

Codex passes a JSON argument (`type`, `last-assistant-message`), and Tyotor summarises it.

## Anything else

Run `tyotor notify "build finished"` (optionally `--title X`) from any script inside a Tyotor pane.
When the GUI isn't running, `tyotor notify` falls back to a desktop notification (`notify-send` on Linux).

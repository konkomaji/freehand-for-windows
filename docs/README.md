# Documentation

Guides for **Freehand for Windows**, the native Rust port of [microsoft/FreeHand](https://github.com/microsoft/FreeHand).

| Guide | What it covers |
| :--- | :--- |
| [Installation](installation.md) | Release download, building from source, sign-in, SmartScreen, uninstalling |
| [CLI and terminal](cli-and-tui.md) | Flags, subcommands, JSON output, every slash command and key |
| [Configuration](configuration.md) | Home folder, `config.json` keys, services, gateway, trust, skills, commands, hooks, MCP, ACP |
| [Troubleshooting](troubleshooting.md) | Certificates, shells, terminal display, paste, undo, API errors |
| [Comparison with upstream](upstream-comparison.md) | What the Python original has that this port does not, and known problems |
| [Architecture](architecture.md) | Crates, the turn loop, transcript recovery, compaction, transports, traces |
| [Windows internals](windows-internals.md) | Job Objects, file locks, atomic writes, ConPTY, clipboard, the MCP broker |
| [Developer guide](development.md) | Building, testing, where things live, releasing |

Read [Known problems](upstream-comparison.md#known-problems) before relying on the web interface, MCP, ACP or
background jobs.

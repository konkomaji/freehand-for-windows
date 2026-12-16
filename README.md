<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme-header-dark.svg">
    <img src="docs/assets/readme-header-light.svg" alt="Freehand. Give the model a freehand!" width="640">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/konkomaji/freehand-for-windows/actions/workflows/ci.yml"><img alt="Windows Rust CI" src="https://img.shields.io/github/actions/workflow/status/konkomaji/freehand-for-windows/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=white&labelColor=0B0B0C&label=Windows%20CI"></a>
  <a href="https://arxiv.org/abs/2612.02442"><img alt="arXiv:2612.02442" src="https://img.shields.io/badge/arXiv-2612.02442-FF4A4A?style=for-the-badge&logo=arxiv&logoColor=white&labelColor=0B0B0C"></a>
  <img alt="Platform: Windows x64" src="https://img.shields.io/badge/Windows-x86__64%20MSVC-0E9FD8?style=for-the-badge&logo=windows&logoColor=white&labelColor=0B0B0C">
  <img alt="Language: Rust" src="https://img.shields.io/badge/Rust-v0.1.5-FF8A2A?style=for-the-badge&logo=rust&logoColor=white&labelColor=0B0B0C">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-3A78FF?style=for-the-badge&labelColor=0B0B0C"></a>
</p>

<p align="center">
  <b>Built by Konko Maji with Antigravity (Gemini 4 Hydrogen)</b> · December 15, 2026<br>
  <sub>Native Windows Rust port of <a href="https://github.com/microsoft/FreeHand">microsoft/FreeHand</a> and the research paper <a href="https://arxiv.org/abs/2612.02442"><i>Freehand: The Bitter Lesson Comes to Agent Harnesses</i></a></sub>
</p>


---

# Freehand for Windows

Freehand is a coding agent for your terminal. It gives the model one shell tool, a short prompt, a memory it can edit
itself, and a meter for context and cost. The model decides the rest.

This project is a Rust port of [microsoft/FreeHand](https://github.com/microsoft/FreeHand) v0.1.5 for Windows. It is one
program, `freehand.exe`, and needs no Python, Node.js or WSL.

> **Status: early.** The terminal interface and `freehand -p` work. The web interface does not work yet, and MCP, ACP
> and background jobs have important gaps. Read [Known problems](docs/upstream-comparison.md#known-problems) before
> you rely on them.

<p align="center">
  <img src="docs/assets/harness-overview.png" alt="Freehand harness overview: shell, self-managed transcript.json memory, and live meter" width="840">
</p>

## Install

You need Windows 10 or 11 (x64) and [Git for Windows](https://git-scm.com/downloads/win).

Download `freehand-v0.1.5-x86_64-pc-windows-msvc.zip` from
[Releases](https://github.com/konkomaji/freehand-for-windows/releases), then run:

```powershell
Unblock-File .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip
Expand-Archive .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip -DestinationPath .\freehand
.\freehand\freehand.exe install
```

Releases are not signed, so Windows may warn you. The [installation guide](docs/installation.md) explains how to check
the download and how to build from source. Source builds include fixes made after v0.1.5.

## Use

Open a new terminal:

```powershell
freehand login                       # sign in with ChatGPT
freehand login anthropic --default   # or save an API key and make it the default

cd D:\your\project
freehand                             # start a session
freehand -c                          # continue the last one
freehand -p "explain this repo"      # one answer, then exit
freehand -p "run the tests" --json   # the same, as JSON lines
```

Inside a session, type `/help` for commands and keys.

## Before you start: there is no sandbox

Freehand runs the model's commands with your Windows permissions and does not ask first. By default those commands also
see your environment variables, including any API keys in them. Read [SECURITY.md](SECURITY.md) before you use it on code
you do not trust.

## What it does

- **Terminal interface** with streaming replies, file completion, image paste, themes, search and a context and cost
  meter.
- **22 services**, including OpenAI, Anthropic, Gemini, OpenRouter, DeepSeek, Bedrock, Azure and Vertex AI, plus ChatGPT
  sign-in and custom gateways.
- **Undo.** `/diff`, `/undo` and `/rewind` use a private Git store and do not touch your repository's history.
- **Sessions** that you can resume, fork, search and export to HTML or Markdown.
- **Limits** on model calls and cost.
- **Your own instructions**: `AGENTS.md`, skills, slash commands and hooks.
- **Usage statistics** across Freehand, Codex CLI and Claude Code.

## How it maps to Windows

| Upstream | This port |
| :--- | :--- |
| Process groups | Job Objects |
| `flock` | `LockFileEx` |
| Unix pseudo-terminal | ConPTY |
| `xclip`, `pbpaste` | Win32 clipboard, including screenshots and files |
| Unix sockets | A `127.0.0.1` port and a random token |

<p align="center">
  <img src="docs/assets/windows-architecture.svg" alt="The six crates of Freehand for Windows" width="880">
</p>

## Upstream benchmark results

The [paper](https://arxiv.org/abs/2612.02442) measured the **Python original**. Averaged over five benchmarks with
GPT-6-astra and Claude Opus 5.5, it reports a 63.2% mean score, $3.41 mean cost per task and 31.7 minutes mean normalized
time. This port uses the same prompt text but **has not been benchmarked**, and its behaviour differs in places.

## Documentation

- [Installation](docs/installation.md)
- [CLI and terminal guide](docs/cli-and-tui.md)
- [Configuration](docs/configuration.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Comparison with upstream and known problems](docs/upstream-comparison.md)
- [Architecture](docs/architecture.md) and [Windows internals](docs/windows-internals.md)
- [Developer guide](docs/development.md) and [Contributing](CONTRIBUTING.md)

## Credits

- **Windows port:** built by **Konko Maji** with **Antigravity (Gemini 4 Hydrogen)**, December 2026.
- **Original project:** [microsoft/FreeHand](https://github.com/microsoft/FreeHand) by Microsoft Corporation. The prompt,
  web files, model data, logos and benchmark images come from it.

```bibtex
@article{zeng2026freehand,
  title   = {Freehand: The Bitter Lesson Comes to Agent Harnesses},
  author  = {Zeng, Zezi and Zhao, Yuke and Tian, Muzhao and Yang, Yifan and Dai, Qi and Liu, Bei and Qiu, Kai
             and Luo, Zhaoxin and Li, Ji and Fu, Rao and Castro, Carlos and Fu, Shengyu and Zhuang, Bohan
             and Zhu, Jihua and Luo, Chong},
  journal = {arXiv preprint arXiv:2612.02442},
  year    = {2026}
}
```

## License

[MIT](LICENSE). Product names and logos belong to their owners and are used only to describe compatibility or credit the
original work. This project is not endorsed by Microsoft, OpenAI, Anthropic or Google.

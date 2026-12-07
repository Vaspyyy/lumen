---
title: The machine
description: What the machine is busy with, and what each tab costs it, read directly from /proc.
---

A build is slow, the fans are loud, a game stutters: something is using the machine, and the terminal you are looking at usually knows nothing about it. lumen reads CPU and memory usage directly from `/proc` — no background daemon or extra package required. If [pulse](/docs/tools/#pulse) is installed, clicking the light opens its full terminal monitor.

![lumen with three tabs. The first reads "cargo build" and shows 5.6 and 4.1G beside its name, the second shows 0.4 and 1.4G. A light at the right of the title bar is lit, and a note under it reads "busy: cpu at 13.2 of 16 cores, most from cargo build (5.6 cores)"](/shots/machine.png)

To open the full interactive monitor from the title bar, install [pulse](https://github.com/Vaspyyy/pulse) (`go install github.com/Vaspyyy/pulse@latest`). Without it, the light and tab meters still work in process.

## The light in the title bar

At the right of the title bar, next to the window's buttons, is a small light. It is **lit when the machine is busy**: the CPU is under load or memory is short. Otherwise it is faint.

Rest the mouse on it and it says why, and how much of the CPU and the memory is in use.

**A click on it opens `pulse`** in a new tab when installed: the full monitor, with every process.

## What a tab costs

A tab whose programs are at work says so beside its name:

| On the tab | Means |
| --- | --- |
| `5.6` | The work of 5.6 CPU cores. Shown from 0.2 on, and lit from 2 on |
| `4.1G` | 4.1 GB of memory. Shown from 1 GB on |

The numbers are for everything the tab's panes have started: a build with all its compilers, a server with all its workers. Rest the mouse on a tab that runs something and it names the heaviest job and the number of processes: `cargo build · 5.6 cores · 4.1 GB`.

So with a few tabs open you see which one the fans are for, without leaving the one you are in.

## What a command costs

With a shell that [marks its commands](/docs/commands/), the mark beside a command says more:

- **While it runs**: what its pane uses right now. `running for 8.2 s · 5.6 cores · 4.1 GB`.
- **When it has ended**: the most memory its pane was seen to use while it ran. `done in 48.2 s · up to 8.9 GB`.

pulse looks every three seconds, so "up to" is the most that was seen: a short peak between two looks is missed, and a command that was over within three seconds may have no number at all. Less than 100 MB is not mentioned.

## What it takes

lumen samples `/proc/stat`, `/proc/meminfo`, and each shell's child subtree (`/proc/<pid>/task/*/children`) only when a tab bar is visible or a command is running. When nothing needs a reading, it does not wake up.

Optional: `pulse` on your `PATH`, or in `~/go/bin` or `~/.local/bin`, for clicking the title-bar light to launch `pulse tui`.

## Settings

In the [config](/docs/configuration/#pulse):

```toml
[pulse]
enabled = true     # false: lumen does not sample /proc
every = 3          # seconds between two looks, from 1 to 60
```

A shorter wait makes the numbers fresher and costs a little more of the machine.

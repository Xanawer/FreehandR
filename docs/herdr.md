# Herdr

[Herdr](https://herdr.dev) runs coding agents in terminals that stay alive: `herdr-core` (`hc`) holds the terminals,
`herdr-app` is the window. A program in a pane can report what it is doing, its session title and a command that
reopens the session, and Herdr shows that in its agents list, its tab bar and its notifications. FreehandR reports
these itself, so `freehand` is a first-class agent there without an integration Herdr has to ship.

There is nothing to set up. Herdr's core marks the terminals it can recover with `OSC7577_TOKEN`; when `freehand`
finds it, the reports below are written to its own terminal. Everywhere else they are not written at all, so a
`freehand` run in another terminal, a pipe or a script is unchanged.

## What is reported

| Sequence | When | What it carries |
|---|---|---|
| `OSC 7501` | a turn starts (`working`), ends (`done`), waits on you (`blocked`), or stands ready (`idle`) | the state, `app=freehand`, the session title and, when blocked, what it waits for |
| `OSC 2` | the session opens, and whenever its title changes | the session title, for the tab |
| `OSC 7577` | the session opens | `freehand --resume <session>` signed with the core's token, so `hc keep` reopens the same conversation in the same pane |

The trust prompt reports `blocked` with kind `question` and the sign-in prompt with kind `auth`. A turn that ends
reports `done`: Herdr treats that as news until you look at the pane, and `idle` once you have. Standing at the prompt
is `idle`.

The first word of the resume command is the name `freehand` was started as, because Herdr runs that word from your
`PATH` rather than a path. A resumed session keeps its model, effort and connection from its own session folder.

## The protocol

Herdr's core reads these from a program's output, so a report is one escape sequence on stdout with no socket and no
helper process. `OSC 7501` fields are `:`-separated; the title and the message are base64, and a record with a field
the core cannot read is dropped whole. `OSC 7577` carries `pid`, `time`, base64 `argv` and a `mac`, which is
`sha256(body:token)` over the fields before it with the token from `OSC7577_TOKEN`.

## Checking it

Start `freehand` in a Herdr pane, then ask the core what it sees:

```sh
hc ls                      # every terminal, with its state and app
hc get <terminal>          # one terminal: state, app, title and folder
```

A `blocked` report wakes a parent agent waiting with `hc wait`, and makes `hc send` refuse to type into a decision
without `--force`. `hc keep` and Herdr's restore after a core restart use the reported resume command.

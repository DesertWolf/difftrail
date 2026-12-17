# Recording a demo GIF

A short GIF at the top of the README sells difftrail better than any text. The
same clip works for Instagram Reels and YouTube Shorts if you also export it as
an MP4. Aim for 15 to 30 seconds.

## What to show

1. difftrail open and **live** in an empty-ish project.
2. Files appearing as an AI agent edits them (the diffs scrolling in).
3. Pressing `←` a few times and `[` to scrub back through a turn.
4. `m` to mark a file reviewed (the green ✓), and `!` landing on a flagged file.
5. `R` rewinding everything to an earlier turn, then `y`.

Keep the terminal around 100 x 30 so the text is readable when the GIF is
scaled down, and use a large font (16 to 18 pt).

## Option 1: vhs (scripted, repeatable)

[vhs](https://github.com/charmbracelet/vhs) records a terminal from a script,
so every take is identical. Install with `brew install vhs`.

Real AI edits are hard to script, so fake them: a small shell script that
writes files with pauses in between looks the same to difftrail.

`docs/fake-agent.sh` (example):

```sh
#!/bin/sh
# Pretend to be an AI agent: a few bursts of edits with pauses between them.
cd "$1"
sleep 2
printf 'fn main() {\n    println!("hello");\n}\n' > main.rs
sleep 1
printf '# Demo\n\nA tiny demo project.\n' > README.md
sleep 4   # a pause longer than --turn-gap starts a new turn
printf 'fn main() {\n    let name = "world";\n    println!("hello, {name}");\n}\n' > main.rs
sleep 1
printf 'API_KEY=sk-live-0123456789abcdef0123456789\n' > .env   # gets a risk flag
```

`docs/demo.tape`:

```
Output docs/demo.gif
Set FontSize 18
Set Width 1200
Set Height 700
Set Theme "Catppuccin Mocha"

Hide
Type "rm -rf /tmp/demo && mkdir /tmp/demo && (sh docs/fake-agent.sh /tmp/demo &) && difftrail --new /tmp/demo"
Enter
Show

Sleep 12s
Left Sleep 700ms
Left Sleep 700ms
Type "[" Sleep 1s
Type "m" Sleep 1s
Type "!" Sleep 2s
Type "R" Sleep 2s
Type "y" Sleep 2s
Type "q"
```

Then run `vhs docs/demo.tape`. For an MP4 as well, add a second line
`Output docs/demo.mp4`.

## Option 2: asciinema + agg (record yourself for real)

[asciinema](https://asciinema.org) records a real session, so you can use a
real agent.

```sh
brew install asciinema agg
asciinema rec demo.cast        # start difftrail, let the agent work, press q, then Ctrl+D
agg --font-size 18 demo.cast docs/demo.gif
```

Trim dead time with `asciinema rec --idle-time-limit 1`.

## Option 3: screen recording (for Instagram / YouTube)

For social video, a plain screen recording often looks best: macOS
`Cmd+Shift+5`, record just the terminal window, then crop to 9:16 for Reels and
Shorts. Split the screen with the agent on one side and difftrail on the other so
viewers see cause and effect.

## Putting it in the README

Save the GIF as `docs/demo.gif` (try to keep it under 5 MB; `gifsicle -O3
--lossy=80` helps), and replace the `DEMO GIF GOES HERE` comment near the top
of the README with:

```md
![difftrail showing an AI agent's edits live](docs/demo.gif)
```

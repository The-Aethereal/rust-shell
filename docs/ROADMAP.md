# Roadmap

What people miss most in tools like this one, and what it would take here. The order is by how many users it would affect. Votes are those of the linked requests at the end of 2026.

| | What | Who asks for it | Size |
|---:|---|---|---|
| 1 | `$(...)` | Many commands that people paste from the web need it. [fish #159](https://github.com/fish-shell/fish-shell/issues/159), 88 votes | Medium: the parser has to nest, and `fork` does the rest |
| 2 | A startup file and aliases | Nobody keeps an interactive shell that forgets `ll` and `PATH` | Medium. Aliases change what a word means while it is being read |
| 3 | `if`, loops, `{ }`, `( )` and functions | Pasted snippets, and `source .venv/bin/activate`. [fish #1439](https://github.com/fish-shell/fish-shell/issues/1439) for subshells, 79 votes | Large |
| 4 | `!!` and `!$` | Habit. [fish #288](https://github.com/fish-shell/fish-shell/issues/288), 96 votes | Small, in the line editor |
| 5 | `${name:-default}` and here-documents | Pasted snippets | Medium |
| 6 | `set -e` and `set -o pipefail` | Scripts. [fish #510](https://github.com/fish-shell/fish-shell/issues/510), 55 votes | Medium: the rules for `-e` are subtle |
| 7 | A prompt that can be changed, and vi keys | [Warp #159](https://github.com/warpdotdev/Warp/issues/159) for vi keys, 269 votes | Small. rustyline has a vi mode |
| 8 | Suggestions from the history while typing | [elvish #322](https://github.com/elves/elvish/issues/322), 32 votes | Small |
| 9 | More than one remembered pipeline, with one memory budget | A single budget would also bound what several large recorded jobs use together | Medium |

Not planned: running a pipeline while it is being typed. Stopping that is one of the two most upvoted requests of [Ultimate Plumber](https://github.com/akavel/up/issues/8). In pitot nothing runs before Enter, and `resume` does not run the first stages again.

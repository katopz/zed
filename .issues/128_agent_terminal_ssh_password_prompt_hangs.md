# Issue 128: agent terminal ssh password prompts hang the lane — interactive spawn must refuse + a 30s class timeout

**Status:** OPEN — filed 2026-12-12 (zed-c178a209@m3, the s436 wake lane; owner directive "no interactive, this happen like 10 times").

## The class

An agent terminal command spawns `ssh <host>` WITHOUT key auth succeeding. ssh falls through to the
interactive `password:` prompt and the terminal tool blocks waiting for stdin that never comes —
the lane hangs until the human notices and kills it. Measured ~10 occurrences across boxes/lanes
(owner count, 2026-12-12); this instance: `ssh -o ConnectTimeout=5 ... katopz@100.85.179.44 2>/dev/null || echo SKIP`
— ConnectTimeout bounds only the CONNECTION, the password prompt is unbounded, and the
`2>/dev/null` hid the auth-failure line that would have explained the fall-through.

Two distinct defects compose:

1. **The agent terminal allows interactive prompts at all.** A non-interactive lane has no stdin
   to offer; a command that wants a password can only hang. The spawn layer (or a wrapper) should
   refuse/deny TTY prompts for spawned commands — `ssh -o BatchMode=yes`-class hardening, or a
   `setsid`/no-TTY spawn so the prompt gets EOF and dies loudly instead of waiting.
2. **No overall command deadline.** The house rules bound heavy remote work, but an ordinary
   one-liner with an accidental prompt waits forever. A default ~30s cap on interactive-read
   commands (or: when a spawned process opens a stdin read with no piped input, kill it at 30s
   with a loud "interactive prompt refused" verdict) converts every future instance of this class
   into a fast, named failure.

## Fix direction

- Terminal spawn: run commands with stdin closed / no TTY (piped EOF), so ssh and every other
  prompt-asking tool fail immediately with its own error instead of blocking.
- Plus the 30s guard: a spawned command that produces no output AND is blocked on read(stdin)
  for 30s is killed with the verdict naming the class (the `timeout`-style backstop lives in the
  terminal layer, not per-command discipline — agents keep forgetting, measured ×10).
- Docs half: AGENTS.md "no interactive ssh" rule gains the mechanical form (stdin-closed spawn),
  so the rule is enforced by the tool, not by memory.

## Reproducer

```
ssh -o ConnectTimeout=5 katopz@<host-without-key> 2>/dev/null
→ hangs at "katopz@<host>'s password:" (unbounded; killed by hand this instance)
```

Expected post-fix: immediate `Permission denied (publickey,password)` exit (stdin closed) or a
30s killed-with-verdict; never a silent hang.

# 039 — Windows build recipe for this fork on the 4090 (durable home)

Status: living document (2026-12-03, zed-38fc5058@amo). Supersedes
`.issues/059_windows_build_recipe_4090.md` (removed; its record lives in
`.docs/038` row 059). The three load-bearing quirks below are mirror-local
patches that a fresh checkout or a `cargo checkout` reset silently loses —
**`script/dev-build-windows-4090.ps1` re-applies both, idempotently, in one
command**. Run it after every fresh clone or checkout reset, before any
`cargo build`.

## Quirk 4 — the script itself must stay ASCII-only (2026-12-07, job 2d295c4f)

Windows PowerShell 5.1 (`powershell`, the rig job runner's `powershell -File`
invocation) reads a BOM-less UTF-8 script as ANSI/cp1252; an em-dash's
trailing byte (0x94) decodes to U+201D, and PowerShell accepts curly quotes
as string delimiters — so every em-dash inside a double-quoted string
truncates that string mid-token and cascades parser errors from that point
down (first hit was line 38, two pages away from the em-dashes). The Dec-3
verified build predates the em-dash prose. The script is now ASCII-only by
construction with the law in its header comment; any future edit must keep
it that way (or save with a UTF-8 BOM — not the default anywhere).
Also 4090-lane: `agent-mail rig run 4090` executes via cmd.exe, not
PowerShell — job commands need cmd dialect (`cd /d`, `&&`, no cmdlets),
with PowerShell entered explicitly via `powershell -File/-Command`
(jobs cec0f7e4/2d295c4f, 2026-12-07).

## Quirk 5 — thin-LTO crashes rustc at the final link (2026-12-17, jobs 01a280b4/01a280f0/01a280f9)

After `cargo clean --release`, the full rebuild reaches the final `zed` bin
link and the **rustc process itself dies** with raw NTSTATUS exits -
`0xc0000005` (ACCESS_VIOLATION, job 01a280b4-ca3e) then `0xc0000409`
(STACK_BUFFER_OVERRUN, job 01a280f0-d8f7, quiet box) - both at the exact
same spot, so deterministic, not co-tenancy. Raw NTSTATUS exit codes mean
the rustc process crashed (a child link.exe failure reports as a normal
linker error instead); on MSVC the LTO stage runs inside rustc's LLVM, and
`[profile.release]` sets `lto = "thin"` + `codegen-units = 1` over a ~180 MB
binary - the classic LLVM stress path. The identical link succeeded on this
box 2026-11-12 and 2026-12-12 (older trees, same toolchain 1.98.1 + MSVC
14.41), so some tree delta since Dec 12 trips it.

Workaround (job 01a280f9-4917, exit 0, 37m01s): kill LTO for the build via
cargo's env profile override, job-local, never committed:

```bat
set "CARGO_PROFILE_RELEASE_LTO=off"
cargo build --release --package zed --bin zed
```

The resulting `zed.exe` (367 MB, non-LTO) is a build-verification artifact:
bigger and slower at runtime than an LTO build. Do NOT feed it to the
Desktop swap flow (`script/dev-rebuild-windows.ps1`) as a daily driver.
Proper fixes to try when someone picks this up: `linker = "rust-lld"`
mirror-local override (if the crash is actually in link.exe interplay), a
newer MSVC toolset (14.42+), or a rustc bump; bisecting the tree delta
(Dec 12 -> Dec 16) is the upstreamable route.

## The recipe (verified working 2026-11-12, job 01a1cfa6, 41m17s)

1. **Toolchain by cwd, never `--manifest-path`**: rustup resolves the
   toolchain from the CWD, not the manifest path. `cargo build
   --manifest-path E:/git/zed/...` from anywhere else falls back to default
   stable (1.93.0 on 4090) → MSRV failure (wasmtime/cranelift 48.x need
   ≥1.95; zed pins `channel = "1.98.1"`). Always `cd E:\git\zed` first, then
   plain `cargo build --release --package zed --bin zed`.
2. **clang-cl via `.cargo/config.toml` `[env]`** (4090-local, written by the
   script): cc-rs must pick clang-cl for the webrtc-sys C++ bridge (MSVC cl
   chokes on modern cxxbridge output — `C2146` at
   `shared_ptr_if_destructible<T, true>`). PATH-prepending and cmd `set CC`
   got swallowed by quoting layers; the cargo `[env]` block is the
   guaranteed-delivery form:
   ```toml
   [env]
   CC = "C:\\Program Files\\LLVM\\bin\\clang-cl.exe"
   CXX = "C:\\Program Files\\LLVM\\bin\\clang-cl.exe"
   ```
3. **`jsep.h` ODR class-key fix** (lives in the CARGO CHECKOUT, wiped on
   re-checkout): `webrtc-sys/include/livekit/jsep.h:38` says
   `class PeerContext;` while the cxx-generated header says
   `struct PeerContext;`. Under clang-cl the TUs mangle per first-seen
   declaration — MSVC mangling distinguishes `class` (V) from `struct` (U)
   — so the defining and referencing TUs produced DIFFERENT symbols for the
   same ctor: `LNK1120` with 4 livekit_ffi unresolveds. Fix:
   `class PeerContext;` → `struct PeerContext;`. macOS is immune (Itanium
   mangling ignores the class-key) — which is why the Mac DMG built clean
   all along.

## Decisions (2026-12-03, zed-38fc5058@amo, self-ruled per the gating law)

- **`[env]` CC/CXX stays 4090-local, never committed.** Cargo's `[env]`
  table is global-only: there is no target-scoped equivalent
  (`[target.'cfg(...)'.env]` does not exist), so committing the clang-cl
  paths would hijack every macOS/Linux developer's `cc` selection. The
  committed `script/dev-build-windows-4090.ps1` writes the block into the
  4090's mirror-local `.cargo/config.toml` (preserving the rest of the
  file); being script-applied, it is reproducible after any reset instead
  of silently lost. Side effect to know: the modified `.cargo/config.toml`
  makes the 4090 zed clone permanently "dirty" for `agent-mail rig sync` —
  that is the visible signal the mirror patch is present, not a defect.
- **jsep.h: carry as the checkout patch; upstream is NOT fixed.** Verified
  live 2026-12-03 against
  `zed-industries/livekit-rust-sdks`: the file still reads
  `class PeerContext;` at BOTH the pinned rev `0a1c519` and `main` — a
  lockfile bump does NOT replace the patch. The script patches the cargo
  checkout in place, guarded (only when the pinned shape is still there).
- **Upstream PR = the GOAT route, parked as outward-facing.** A one-line PR
  to `zed-industries/livekit-rust-sdks` ("jsep.h: declare PeerContext as
  struct to match the cxx-generated header") fixes every Windows
  clang-cl builder and retires quirk 3 entirely. Opening it uses the
  owner's GitHub identity — an outward-facing action, so it is parked
  here rather than executed by an agent. If it lands, delete quirk 3 from
  this doc and the script, and drop the checkout patch.
- **A `[patch]` fork is the fallback** if the upstream PR stalls: fork the
  repo, commit the one-line fix, point the three `livekit*` git deps at
  the fork. Not done today — it churns `Cargo.toml`/`Cargo.lock` for
  every platform for a Windows-only fix.

## The zed.exe swap (issue 059 task 3)

Resolved before this doc: `C:\Users\katop\OneDrive\Desktop\zed.exe` is the
2026-11-24 build and the staged `zed-new.exe` is gone — the armed swap
completed on its own once the running instance exited. Nothing left to do.

## Refs

- Build log: `C:\Users\katop\.agent-mail\jobs\logs\01a1cfa6-8ce9-7a11-b895-f84763c6bd18.log` (exit 0, 41m17s)
- Symbol-level evidence: archive `jsep.o` defines `??0NativeSetRemoteSdpObserver@livekit_ffi@@QEAA@V?$Box@VPeerContext` (V=class) while `peer_connection.o` references `...U?$Box@UPeerContext` (U=struct)
- Session: zed-ca210ada@m3, 2026-11-12 (the capture); zed-38fc5058@amo, 2026-12-03 (this doc + the script)

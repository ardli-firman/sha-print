# ShaPrint desktop app

Tauri shell for the Windows-only IPP print-sharing MVP (issues #29–#41). It replaces the WPF
application as the product path and lives beside the .NET projects while the transition lasts.

## What exists today

- A Tauri window rendered by React + TypeScript, with one modular Rust crate in `src-tauri`.
- A runtime coordinator that owns the client proxy and server sharing runtimes: it starts them,
  publishes their live status to the window, and stops them cleanly when the app quits.
- Lifecycle: the app registers itself for the current user's Windows login (per-user `Run` key, no
  elevation), starts without a window from that launch, and closing its window hides it to the
  notification area. An explicit **Quit ShaPrint** in the tray menu stops the background services and
  exits; previously enabled Server Sharing is restored at login. The window turns login startup on
  or off (ADR 0006).
- Print problems: one surface explains the latest failed job with a stable code, a message derived
  from that code and the queue, and the single action that resolves it. A record holds no field a
  Network Channel value or document could travel in, the server reports only failures observed after
  authorization, and a print path that is not running names its recovery action beside Start
  (ADR 0008).
- Local troubleshooting (#172): **My printers > Troubleshoot** inspects the selected native
  Client queue, pending print jobs, local spooler, and client proxy on Windows and Linux. Passive
  runs return available evidence within 15 seconds, distinguish failed checks from inconclusive
  or inapplicable checks, and can be rerun. Closing discards the session; late results cannot
  replace a new session. Pending or unreadable job state blocks eligibility, and this first slice
  inspects the selected Trusted Server identity and shared printer through existing operations.
  On Windows, an explicit **Send test print** rechecks prerequisites and default Requested media,
  then draws one diagnostic page through the installed native Client queue. Submission acceptance
  and uncertainty remain separate from the user's physical-output confirmation. Closing does not
  cancel submitted work; retries require fresh checks. Linux has no send action until #176.
  See [the verification record](../../docs/test-print-troubleshooting-175-verification.md) for evidence and open native checks.
- Moving from the previous .NET app: the import reads `%LOCALAPPDATA%\ShaPrint` read-only and takes
  the Network Channel where the user set one. Printer queues are selected again in this app, no
  certificate approval is imported, and a second start changes nothing (ADR 0007).
- Server sharing: the user selects local Windows printer queues and starts or stops sharing
  explicitly. The IPPS endpoint answers `Get-Printers` and `Get-Printer-Attributes`, and accepts
  `Print-Job` only for a selected shared queue when the configured Network Channel matches.
- Windows submission decodes client PWG Raster pages and renders them through the installed local
  printer driver, preserving common media size, color, duplex, and copy settings. A fake
  adapter exercises the real TLS/IPPS request path without printing during integration tests.
- The server identity's SHA-256 fingerprint stays stable in app data. A client can manually enter a
  host or host:port, inspect the presented fingerprint without querying printers, explicitly approve
  it, and list printers only while the live fingerprint matches the saved approval. Changed
  fingerprints remain blocked until explicit reapproval.
- The client proxy listens on `127.0.0.1:48632` (ADR 0014). A native client queue routes through it with
  `ipp://127.0.0.1:48632/ipp/print/{encoded-server-host:port}/{encoded-printer-name}`. The proxy
  replaces the local printer URI with the approved server's IPPS URI and supplies the Network
  Channel. Windows stores that client credential with DPAPI; the salted verifier remains the
  authorization form used by server sharing.
- A client user can install the native Windows queue for any printer an approved server is sharing.
  ShaPrint derives the queue name and destination, refuses to install for a server that is not
  approved, no longer shares that printer, or while the local proxy is stopped, and then asks for
  administrator permission once. Re-installing lands on the same queue without disturbing it, and the
  queue keeps working after ShaPrint restarts because the proxy autostarts.
- Network Channel storage retains a salted SHA-256 verifier with a fresh 128-bit salt per
  configuration. Older unsalted verifier files are treated as unconfigured and require the user to
  set the Network Channel again. The plaintext value is never returned through IPC or written to
  logs, status, or UI after configuration.
- Discovery: while sharing runs, the server advertises its shared queues over multicast DNS, and a
  client browses for nearby servers and lists them live. Acting on a discovered server only fills in
  the address and starts the same certificate review; a discovered server is never trusted on the
  strength of its advertisement, and manual address entry keeps working where discovery cannot reach.
- Two machine-wide setup actions may request administrator approval: starting Server Sharing when
  inbound IPPS or discovery access is missing, and installing a client printer queue. Starting again
  with complete firewall rules needs no prompt; selecting queues, stopping sharing, fingerprint
  review, discovery, channel configuration, login startup, and import run unprivileged (ADR 0013).
- Typed IPC: commands and status events use serializable DTOs, and failures carry stable codes
  (`invalid-input`, `unknown-service`, `invalid-state`, `timeout`, `unsupported`,
  `server-unavailable`, `server-untrusted`, `server-identity-changed`, `not-authorized`,
  `printer-not-shared`, `queue-unavailable`, `internal`).
- Least-privilege capabilities: the main window may call the shell's commands and listen for status
  events, and nothing else (no shell, filesystem, dialog, or remote content access).

Remaining client work: none from the Windows MVP. On Linux (ADR 0018), `shaprintd` supervises the
client proxy and server sharing runtimes outside Tauri over the local `/run/shaprint/shaprintd.sock`
Unix socket, `shaprintctl` queries and controls the daemon from local shells, AlmaLinux 9 and 10
RPM packages (`packaging/linux/rpm/shaprint.spec`), and Debian 11 & 12 / Ubuntu 22.04 & 24.04 DEB packages (`packaging/linux/deb/`)
install the unprivileged `shaprint` machine account, `shaprintd.service` systemd unit, `/etc/shaprint`
non-secret configuration, and `/var/lib/shaprint` durable identity/state directory (#124, #125, #134, #135, #136, #137, #138).
Signed Stable and Nightly RPM and DEB repositories (`scripts/linux-repo/publish-repo.sh`, #139) are published with GPG
signatures, enforce single package identity replacement, and preserve all machine state and credentials across channel switches.
Linux support has completed the full qualification support gate (`tests/linux_qualification.rs`, #140) across all six supported
distribution versions, all four Client/Server OS role combinations, Stable <-> Nightly channel switching, GNOME & KDE Wayland/X11
desktop sessions, and representative driverless network & USB local CUPS queues with visual raster equivalence.

## Development

Bun drives the frontend toolchain; Rust and Bun are the only requirements (plus the Tauri
prerequisites for the desktop target).

```bash
bun install          # frontend dependencies
bun run typecheck    # TypeScript
bun run test         # vitest
bun run tauri dev    # desktop app with hot reload
bun run tauri build  # Windows installer (NSIS + MSI)
```

Core Rust checks run from `src-tauri` without the desktop runtime feature, so the fake-adapter IPPS
integration tests do not require GTK or a native window system:

```bash
cargo fmt --all -- --check
cargo clippy --no-default-features --all-targets -- -D warnings
cargo test --no-default-features
```

Desktop CI runs the default `desktop` feature on Windows and Ubuntu 24.04. The Linux job
installs Tauri and CUPS dependencies and checks for the binaries used by the isolated
spooler tests. The native Windows Client queue and Task Scheduler checks remain separate
Cargo commands on the Windows runner.

### Optional Nextest runs

Normal PRs, pushes, Nightly and `make test` keep using Cargo. To try Nextest locally, install
[cargo-nextest](https://nexte.st/docs/installation/pre-built-binaries/) on PATH. CI pins
0.9.155. The Bun wrapper also looks in `src-tauri/target/tools/nextest` if the command
is absent on PATH. A project-local copy is removed by `cargo clean`.

From `apps/desktop/src-tauri` with Bun, Rust and the desktop prerequisites installed,
run one of the following commands. Windows needs an elevated terminal for the full
suite because the application binaries require elevation. A restricted session can
use `--integration` to run only the top-level integration test files.

| Command | Purpose |
| --- | --- |
| `bun scripts/test-runner.ts run` | Run Nextest followed by `cargo test --doc` |
| `bun scripts/test-runner.ts run --integration` | Run integration tests only |
| `bun scripts/test-runner.ts bench` | Compare full warm test runs |
| `bun scripts/test-runner.ts bench --integration` | Compare integration tests only |
| `bun scripts/test-runner.ts bench --cold` | Add one empty-target build and test per runner |

The repository-root equivalents are `make test-nextest`, `make bench-nextest`, and
`make bench-nextest-cold`. Append `SCOPE=--integration` for the smaller scope.
With Nextest on PATH, `cargo nextest run --test sharing` selects a single integration
target. Use `cargo nextest show-config test-groups -P ci` to inspect serialization.
Both profiles disable retries, report tests over five seconds and serialize tests
sharing spooler state. Ignored native tests remain opt-in.

### Comparing runners

Under **Actions → Desktop CI → Run workflow**, choose a `rust_runner` value of
`cargo`, `nextest`, `benchmark` or `benchmark-cold`. Leave `benchmark_sccache` off
when comparing runners. Benchmark mode prebuilds the test binaries and alternates
the order for three pairs of runs. The job summary shows wall-clock seconds including
test discovery, execution and runner startup. The full suite runs doctests once
outside the timed commands. A failed command stops the comparison.

Cold mode fetches host dependencies before measuring and uses a separate empty
target directory per runner. It requires space for another full build. It preserves
the regular target directory and shares the Cargo registry. Compare medians for the
same OS, commit and scope. Check the passed and skipped test counts in the logs.
Consider switching the default only after a repeatable 20% or greater reduction
on full warm runs without regressions in coverage or reliability.

### Rust integration tests

`tests/sharing.rs` covers query behavior and sharing lifecycle. `tests/print_jobs.rs` submits a
Print-Job through a live TLS/IPPS endpoint with a fake printer adapter, including authorization,
queue selection, supported document format, common settings, Stop behavior, and the failure the
server user sees when the spooler refuses a job.
`tests/server_connections.rs` verifies first-use review without a printer query, persistent approval,
changed-certificate blocking, and explicit reapproval.
`tests/client_proxy.rs` sends a native-queue IPP request through the loopback proxy, the pinned TLS/IPPS
endpoint, and a fake printer adapter; it checks common settings, that a local driver cannot
override the configured Network Channel, and the failure the client user sees when forwarding fails
or the server rejects the job. A Windows machine with an installed native IPP queue is
still needed to smoke-check the spooler-to-loopback path.
`tests/queue_installation.rs` installs a queue for a printer a live server is sharing, checks the
derived name and the elevated handoff, and then prints through the installed queue's URI to the fake
printer; it also covers an unapproved server, an unshared printer, and a dismissed prompt.
`tests/legacy_import.rs` runs the import from the previous .NET app against real files: what the
report says, that the previous files are untouched, that queues are never activated, and that
repeating the import changes nothing.
`tests/discovery.rs` runs the real advertiser and the real browser over real sockets: a server appears
with the queues it shares, disappears when sharing stops, a discovered server still requires
fingerprint approval before any printer is listed, and a manual address still works when discovery
reaches nothing. Two servers that advertise the same label stay two entries, because a nearby server
is identified by the address a user reviews. The tests ask loopback instead of the multicast group,
because a test machine usually cannot take port 5353 from whatever multicast DNS responder it already
runs; the wire format, the query/answer exchange, the withdrawal, and the cache are the production
ones.

On Windows, smoke tests are ignored by default because they need real spooler state. From
`apps/desktop/src-tauri`, set a local printer queue with its working manufacturer driver and run:

```powershell
$env:SHAPRINT_WINDOWS_SMOKE_PRINTER = "Your local printer queue"
cargo test --no-default-features --lib smoke_renders_a_raster_page_to_a_real_queue -- --ignored --nocapture
```

Confirm the test passes and the printer produces one A4 page with a 1-inch black square located
1 inch from the top and left of the sheet. This uses the installed local driver and also works
with USB inkjet queues such as Epson L3210. Compare a Windows Test Page printed directly through
the original queue with one printed through the installed ShaPrint client queue; both must render
normally, without raster headers or encoded data on extra pages. A successful spooler job alone
does not prove correct physical output.

For paper alignment, compare the same document in the same application through the original
queue and the ShaPrint queue, requesting A4 with F4 paper loaded. The content should start at the
same top position and the unused length should remain below it. Also exercise a server queue whose
default is a custom F4 form: the A4 job must replace that default for this print job. The adapter
clears inherited custom-size fields and asks the installed driver to validate the requested settings;
omitted job-level media and orientation are resolved from the first raster page's physical size.

For the native client queue, close any running ShaPrint instance (the test binds ports 48631 and 48632)
and run it from an **elevated** prompt:

```powershell
cargo test --no-default-features --test queue_installation -- --ignored --nocapture
```

It installs a real queue for a temporary loopback server through the product's own installer, prints
a page through the installed queue, checks the fake server adapter received it, and removes the
queue. `tests/client_proxy.rs` covers a native queue's print path with a queue the smoke script
creates; this one covers the elevated helper's install path and end-to-end printing from an installed
queue. Everything up to the spooler call is covered without Windows.

## Layout

```
src/                 React UI: typed IPC clients, status/sharing/trust hooks, settings and printer panels
src-tauri/src/
  domain/            Printer queues, native client queues, the server fingerprint, nearby servers,
                     print failures, setup policies, error codes
  application/       Runtime coordinator, sharing, discovery, setup, startup, migration, and
                     queue-installation use cases
  adapters/          Print spooler, queue installer, IPPS endpoint, client TLS trust, identity,
                     discovery, elevation, login registration, DPAPI, previous-app settings
  ipc/               Tauri command adapters, serializable DTOs, status event bridge
```

Boundaries follow ADR 0002. ADR 0003 and ADR 0014 record the IPPS endpoint and dedicated high ports;
ADR 0013 records inbound access on Server Sharing start. ADR 0004 and ADR 0014 record server discovery and
cross-VLAN reachability; ADR 0005 and ADR 0017 record how a native client queue is named, created, and repaired;
ADR 0006 and ADR 0012 the desktop lifecycle, auto-updater, and persistent sharing; ADR 0007 the
migration from the .NET app; ADR 0008 how print failures reach the window; ADR 0009 the intent-driven UI flow;
ADR 0010 and ADR 0017 server driver rendering and fixed media catalog; ADR 0015 nightly releases; ADR 0016
mobile client architecture; and ADR 0018 Linux CUPS and system-daemon architecture. Command handlers only validate, translate, and
delegate; domain rules stay independent of Tauri and the operating system; secrets and print job
content never reach logs, status payloads, or the UI.

## Finding nearby servers

While sharing runs, the server answers queries for `_shaprint-ipps._tcp.local.` and carries one
`queue` entry per shared printer, so a client can show what a server shares before it trusts it.
Stopping sharing withdraws the advertisement: the server sends the withdrawal back to the clients
that asked recently, and answers no further query. A client that sees no withdrawal still forgets an
advertisement within seconds, so a server that crashes does not linger in the list. The responder
binds dedicated multicast DNS port UDP `48633` across all active non-loopback IPv4 interfaces with
`TTL = 32` so networks with multicast routing or mDNS reflection can discover nearby servers across subnets (ADR 0014).

A browsing client needs nothing from the firewall: it queries UDP `48633` and receives answers. A server
must accept incoming queries, so starting Server Sharing checks effective Windows Firewall inbound rules
for UDP `48633` as well as inbound TCP on port `48631` (ADR 0013, ADR 0014), requesting administrator
permission only if rules are missing. For cross-VLAN environments where multicast is blocked, manual
host/IP entry connects directly, and trusted servers are retained with live unicast health checks.

## Sharing over IPPS

While server sharing runs, the endpoint listens on dedicated port TCP `48631` (ADR 0014), answers IPP printer queries, and
accepts `Print-Job` only when the request carries the configured Network Channel and targets a queue
currently shared. It advertises and accepts only `image/pwg-raster` in 8-bit sRGB or grayscale with a fixed
media catalog (ADR 0017). The server decodes these pages and renders them through the selected queue's installed driver;
PDF, OXPS, PCLm, and octet streams receive IPP `client-error-document-format-not-supported`
without submission (ADR 0010). A client can print PDF or Word documents from its applications,
because the native IPP driver converts those documents into the advertised raster format.
After updating an older server or driver capabilities, users can use the "Repair paper sizes" action in the
UI to refresh Windows client queues without manual reinstallation (ADR 0017). Leave the original
manufacturer queue installed on the server.
The port is dedicated TCP `48631`, not 631 (which belongs to Windows' own IPP service) (ADR 0014). Clients verify and
explicitly approve the server certificate before querying printers; changed fingerprints block queries until explicit
reapproval. Before Server Sharing starts, ShaPrint checks Windows Firewall access and requests administrator
approval to add the required rules only if they are missing (ADR 0013). Declining approval keeps sharing stopped
with a clear retry path; the other elevated action is installing or repairing a client queue, described next.

## Client queues

A client user approves a server, lists its shared printers, and installs one. ShaPrint derives the
queue name from the printer and the server address (`Office Printer (ShaPrint 10.0.0.5-48631)`, with
the `:` folded to `-`), points the queue at
`ipp://127.0.0.1:48632/ipp/print/{encoded-server}/{encoded-printer}`, and creates it in the elevated
helper with `Add-Printer -Name <queue> -IppURL <url>` (ADR 0005, ADR 0014). The queue name and URL travel through
environment variables, never through the script text, so a printer name cannot change the command.

Installing is idempotent, and it never removes a queue. Because the name is derived from the printer
and the server address, a queue that already carries that name already points at the right
destination, so ShaPrint reports success without touching it. If the name is taken by a queue
pointing somewhere else, ShaPrint does not take it over: it reports the conflict and names the action
— remove that printer in Windows, then install again.

The queue is a normal Windows spooler queue, so it survives ShaPrint restarts; the client proxy
autostarts to carry its jobs. Removing it stays a manual action in Windows' printer settings, or paper
sizes and cached capabilities can be refreshed in place via the "Repair paper sizes" action (ADR 0017).

The helper reports only a classified reason through its exit code and keeps Windows' text on
standard error, and the app turns that reason into the advice the user reads — for example a stopped
Print Spooler names the service to start. Exit codes 10–17 are the classified failures; anything
else, including a crash, is reported as an unexpected failure rather than misattributed. The app
terminates a helper that overstays its deadline instead of hanging.

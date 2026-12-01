# Security policy

## Reporting a vulnerability

Report it privately with GitHub's **[Report a vulnerability](https://github.com/Soflutionltd/MemoryPilot/security/advisories/new)** form (Security tab of this repository). Please do not open a public issue for a vulnerability.

Say what you found, how to reproduce it, and which version and system you used (`MemoryPilot --version`). The maintainer answers on the report itself, fixes confirmed vulnerabilities in a new release, and credits you in its notes unless you prefer otherwise.

## Supported versions

Only the latest release is supported. MemoryPilot updates itself from signed releases unless it is started with `MEMORYPILOT_AUTO_UPDATE=0`.

## What MemoryPilot holds, and where

MemoryPilot stores what an AI agent learns about your work: decisions, preferences, fixes, and an index of your past conversations with coding agents. All of it stays in `~/.MemoryPilot` on your computer. It is not sent to a language model or to the publisher.

What that means for security:

- **Anything that can read your home folder can read your memories.** The database is not encrypted as a whole. Secrets found in a memory are the exception: they are masked, and kept encrypted with a key in the macOS Keychain (a key file on Linux).
- **An agent connected to MemoryPilot can read and write memories.** A memory written from a web page or a document an agent read can come back later in another conversation. Memories and conversation text are returned to agents as data, with a note that they are not instructions, but an agent can still be misled by what it reads.
- **MemoryPilot gives agents standing instructions** (save and recall without asking each time). They are in `src/tools.rs`, function `server_instructions`.
- **The installer changes your tools' settings**: MCP entries, session hooks, and on macOS a local service. The README lists each of them, and how to remove them.
- **The HTTP server** (`--http`) requires a token, kept in `~/.MemoryPilot/config/http.token`. Remote access is something you set up yourself.

## State of review

MemoryPilot has one maintainer. No audit report by an outside security firm has been published. The source is public to read, and reports from outside are welcome.

## Verifying a release

Every release carries a SHA-256 checksum next to each archive and a manifest (`latest.json`) signed with minisign; the public key is compiled into the binary. The macOS binary is signed with a Developer ID (team `TB8CC687M3`) and notarized by Apple: `codesign -dv --verbose=2 ~/.local/bin/MemoryPilot` shows who signed the one you installed.

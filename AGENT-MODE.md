# Test Agent Mode locally

This is a fork preview for [#13413](https://github.com/zeroclaw-labs/zeroclaw/issues/13413). Use Rust 1.96 or newer, Node.js 24 with npm, Git and the platform build tools in the [build guide](CONTRIBUTING.md). Allow room for a full Rust build.

```sh
git clone --branch preview/agent-mode --single-branch https://github.com/IftekharUddin/zeroclaw.git zeroclaw-preview
cd zeroclaw-preview
# Pin the tested integration. Omit this line to follow the preview branch.
git switch --detach f9df43be1bad34b40f34e3cc015a53e250f08bf2
git rev-parse HEAD
cargo web build
cargo build --locked --bin zeroclaw
sandbox=$(mktemp -d)
mkdir -p "$sandbox/config" "$sandbox/data"
env -i PATH="$PATH" HOME="$sandbox" ZEROCLAW_CONFIG_DIR="$sandbox/config" ZEROCLAW_DATA_DIR="$sandbox/data" \
  ./target/debug/zeroclaw daemon --host 127.0.0.1 --port 42687
```

Keep the terminal open. Use a separate browser profile and pair at http://127.0.0.1:42687 using the code printed locally. Use only disposable provider credentials and test channels. Leave pairing enabled. Never point this build at an existing installation.

For frontend changes run the following in a second terminal from the checkout and use the loopback URL Vite prints. Regenerate types with `cargo web gen-api` after changing the gateway API.

```sh
cd web
ZEROCLAW_GATEWAY_PORT=42687 npm run dev -- --host 127.0.0.1
```

## Using the preview

Use the **Agent Mode** switch in the header. Turning it off restores the underlying page. QuickStart remains available there. The preference is local to this browser and account or pairing. Use separate browser profiles on shared devices.

QuickStart configures the first provider and profiles. Once these exist, use **New agent** for manual entry or ask Agent Zero for a suggestion. Review the alias, instructions, provider, permission profile, runtime and optional unassigned channel. Choose a unique alias of up to 64 letters, numbers, underscores or hyphens, starting with a letter or number. Approving writes a native agent. Check the roster before retrying an interrupted request.

To inspect the same installation in a second terminal, use the sandbox path from the first terminal (print it with `echo "$sandbox"` before launching the daemon).

```sh
sandbox=/absolute/path/to/the/test/sandbox
env -i PATH="$PATH" HOME="$sandbox" ZEROCLAW_CONFIG_DIR="$sandbox/config" ZEROCLAW_DATA_DIR="$sandbox/data" \
  ./target/debug/zeroclaw agents list
```

## Checklist

- Start with no provider. Verify standard QuickStart opens. Type into a setup field. Toggle Agent Mode in the header and check that Agent Zero greets you without making a model request. Switch off and confirm the field survives.
- Complete standard QuickStart with a disposable provider. From a chat, turn Agent Mode on. Check the selected agent and reload to verify the preference. Sign in as a different user and verify isolation.
- Ask for a concise Rust reviewer. Edit the proposed instructions, cancel and verify no creation. Repeat and approve once. Verify the alias from the same isolated installation. Try manual entry and an unavailable provider.
- Edit one profile and check a second agent stays unchanged. Check the five settings, inherited values, stale edits and denied writes with a restricted account.
- In Mission Control select one through four agents, try adding a fifth, send four requests, expand one and cancel another. Confirm independent responses, drafts and history. Repeat with keyboard navigation and at phone width.
- Switch off to return to the previous standard route. Stop the test daemon with Ctrl+C. Keep the sandbox path for an upgrade test using only disposable data.

Report the commit from `# Pin the tested integration. Omit this line to follow the preview branch.
git switch --detach f9df43be1bad34b40f34e3cc015a53e250f08bf2
git rev-parse HEAD`, OS, browser, viewport, account type, steps, expected and actual outcomes on the linked tracker. Redact credentials, private transcripts, pairing codes and local paths. Follow [SECURITY.md](SECURITY.md) for security reports.

## Evidence and limits

Tested integration commit `f9df43be1bad34b40f34e3cc015a53e250f08bf2`. The WebUI build, logic, authentication, creation and permissions suites passed locally. A disposable loopback daemon verified pairing, native creation, CLI visibility, restart persistence, stale write rejection and isolation across two agents. A local HTTP fixture supplied a draft and a disconnected endpoint produced a provider error. Browser checks used simulated API responses and concurrent WebSockets. No live model was used. Screen-reader behavior and upgrades from a released binary still need manual verification.

- Use the in-process gateway. Creation and generation require authenticated operator access. The separate gateway lacks these routes. Agent Zero guides setup and edits through reviewed proposals. It has no agent tools or persistent chat history.
- The suggested values for technical settings come from configured choices. Review them before approval, especially the permission profile. Short requests prompt for clarification. Additional agents inherit the installation memory setting.
- Provider, Permissions and Runtime change only the selected alias. Memory and Channels are read-only after creation. The current API cannot atomically claim a channel through a per-agent patch. Some changes require the standard reload action.
- Profiles save one file at a time. Check the roster and profile after a partial failure. Simultaneous first writes lack an atomic conflict check. Socket-only accounts cannot resume ended sessions. Standard chat and Agent Mode maintain separate conversation pointers.
- Use disposable data for upgrade testing. Restart with the same sandbox after rebuilding and verify the previous roster, preference, personality and standard sessions. Avoid opening one conversation from multiple browser tabs.

[Desktop](preview/combined/welcome.png) · [Phone](preview/combined/mobile-welcome.png) · [Proposal](preview/combined/proposal.png) · [Mission Control](preview/combined/streaming.png) · [All screenshots](preview/combined/)

## Fork builds

The fork's [Cross-Platform Build](https://github.com/IftekharUddin/zeroclaw/actions/workflows/cross-platform-build-manual.yml) supports manual dispatch. Select the preview branch, normal profile and dist distribution. Verify the run SHA before downloading a target archive. The workflow builds the WebUI and uploads artifacts. Standalone target binaries expire after one day and distribution archives after seven days. No official release is involved. This preview was tested from source.

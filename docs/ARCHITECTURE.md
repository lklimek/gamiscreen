# Architecture

## Technology Stack

- Rust for the server and clients
- React + TypeScript + Vite for the web app
- Pico CSS for styling
- Timekpr‑Next for Linux session control/locking
- SQLite for storage (migrations applied on startup)

## System Overview

- Server: handles authentication, tracks remaining/usage, applies reward logic, and serves the web assets.
  - Modular update/usage logic to support multiple client platforms.
- Web App: parent and child UI to view remaining time and grant rewards.
- Clients: Linux and Windows clients available; Android client planned.

## Calendar and usage

A child has a versioned calendar consisting of weekly windows and family-local date overrides. Each version stores the timezone used to interpret its rules. A specific date overrides a weekly rule for overlapping minutes. Gaps deny access. Task deadlines only organize task lists. The API returns explicit current access to the web calendar.

The server retains the minute-based agent protocol. Effective minutes are projected to the first denied minute within the next 24 hours, assuming continuous use. The projection includes a minute already paid for and follows transitions across allowed windows. Agents poll while locked without adding usage. Calendar edits publish updated access over SSE. The native agent aligns polling to minute boundaries. If refresh fails, the last known permission and the offline failsafe bound continued use.

A device sends UTC epoch minutes for observed unlocked sessions. One SQLite transaction records observations per device, classifies usage against the plan revision in effect at the observed minute, and charges at most once per child and minute. An observed blocked minute and a free minute each have zero cost. New earned observations settle against available credit when received. The current paid minute remains usable until it ends. History includes pre-calendar observations under a legacy category.

The existing reward and debt ledger remains available. Approved tasks grant positive minutes. Parent adjustments and outstanding loans keep their prior accounting semantics. Calendar access remains independent of task completion.

See the [calendar guide](CALENDAR.md) for API and rollout details.

## Platform Clients

### Linux
- Runs as a systemd user service per child account.
- Locks the session via DBus (`org.freedesktop.login1`). Requires a polkit rule for non-interactive lock.

### Windows
- A SYSTEM-level Windows Service (`GamiScreenAgent`) runs at boot and monitors session events.
- For each logged-in user, the service spawns a session agent (`gamiscreen-client session-agent`) in the user's security context using `WTSQueryUserToken` + `CreateProcessAsUserW`.
- Each session agent reads the user's token from Windows Credential Manager, sends heartbeats, shows toast notifications, and locks the workstation via `LockWorkStation` when time runs out.
- See docs/WINDOWS.md for the full architecture.


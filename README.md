## TL;DR

Gamiscreen is a self-hosted family screen-time calendar. Parents schedule free time, earned time, and blocked hours for each child. The server counts observed screen time across devices, including free use.

## Features

- Edit a recurring weekly plan and override individual dates in the family timezone. Unscheduled hours are blocked.
- Import a JSON schedule with a preview before replacing the plan. See the [calendar guide](docs/CALENDAR.md).
- Award minutes for tasks. Earned windows spend the reward balance. Free windows work with zero credit.
- See each child’s current access, credit, daily usage and usage history. Linux and Windows agents enforce the server decision.
- The server embeds the management web app and the client update manifest.

## Platforms

- Linux client: supported today.
- Android client: planned.
- Windows client: supported.

Build requirements: Rust **1.99.1**, Node.js **26.13.0 LTS**, and (for Android) JDK **25 LTS**. See [installation](docs/INSTALL.md) and [Android tooling](docs/ANDROID.md).

## Get Started

- Install and run the server, then set up the Linux client on your child’s device.
- Start here: docs/INSTALL.md

## Learn More

- Architecture and technology stack: docs/ARCHITECTURE.md
- Usage and workflows (parent/child, CLI): docs/USAGE.md
- Auth and access control details: docs/AUTH.md
- Configuration (server & client): docs/CONFIGURATION.md
- Docker setup: docs/DOCKER.md

## Project Layout

- `gamiscreen-server/`: Rust server exposing REST API and serving the web UI. Example config: `gamiscreen-server/config.yaml.example`
  - Public update manifest at `/api/update/manifest` (embedded at build time from GitHub Releases).
- `gamiscreen-web/`: React + TypeScript SPA. See `gamiscreen-web/README.md` for dev details.
- `gamiscreen-client/`: Linux agent and CLI (Timekpr‑Next integration).

## Credits

- Screen lock strategy on Linux is adapted from Timekpr‑nExT by its author(s).
- 

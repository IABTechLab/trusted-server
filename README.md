# Trusted Server

Trusted Server is an open-source edge runtime from IAB Tech Lab that acts as a hyper-intelligent reverse proxy for publishers. It can sit at the CDN perimeter or behind the publisher's existing CDN as a backend in front of origin. Every page and ad request passes through it, so Trusted Server sees the content and the ad stack in the same request path and can act on both at once. It gives publishers a durable first-party identifier and stronger signal in restrictive browser environments (like Safari), auctions that run server-side at the edge instead of in the browser, and fewer third-party scripts on the page. It needs little or no change to the publisher's CMS or monetization stack. Trusted Server is written in Rust and compiled to WebAssembly. Through EdgeZero, one codebase runs on Fastly Compute, Cloudflare Workers and Akamai’s Spin, or as a native Axum server for container-based deployments.

## Documentation

The guide in `docs/guide/` (published at the link below) is the source of truth for human-readable documentation. This README is a brief overview.

**[Read the full documentation →](https://iabtechlab.github.io/trusted-server/)**

| Guide                                                                                   | Description                                |
| --------------------------------------------------------------------------------------- | ------------------------------------------ |
| [Getting Started](https://iabtechlab.github.io/trusted-server/guide/getting-started)    | Installation and setup                     |
| [Architecture](https://iabtechlab.github.io/trusted-server/guide/architecture)          | System architecture overview               |
| [Configuration](https://iabtechlab.github.io/trusted-server/guide/configuration)        | Configuration reference                    |
| [Trusted Server CLI](https://iabtechlab.github.io/trusted-server/guide/cli)             | `ts` CLI install and command reference     |
| [Integrations](https://iabtechlab.github.io/trusted-server/guide/integrations-overview) | Partner integrations (Prebid, Lockr, etc.) |

## Quick Start

See the [Getting Started guide](https://iabtechlab.github.io/trusted-server/guide/getting-started) for installation and setup instructions.

```bash
# Build per adapter (target-matched aliases from .cargo/config.toml)
cargo build-fastly       # Fastly adapter + core (wasm32-wasip1)
cargo build-axum         # Axum dev server (native)
cargo build-cloudflare   # Cloudflare Workers (wasm32-unknown-unknown)

# Install the host-target CLI for your current platform
cargo install-cli

# If your shell cannot find `ts`, add Cargo's bin directory to PATH
export PATH="$HOME/.cargo/bin:$PATH"
ts --help

# Create local config, then edit placeholders before validation
ts config init
# Edit trusted-server.toml. Server auctions use map-shaped
# [auction.providers.<id>] and [auction.bidders.<id>] tables.
ts config validate

# Audit a public page with Chrome/Chromium to bootstrap a draft config
ts audit generate https://publisher.example

# Run tests (Fastly/WASM crates — requires Viceroy)
cargo test-fastly

# Run tests (Axum native adapter)
cargo test-axum

# Run tests (Cloudflare Workers adapter — native host)
cargo test-cloudflare

# Run tests (Spin adapter — native host)
cargo test-spin

# Start local server — Axum (no Fastly CLI or Viceroy required)
# Prepare config and secrets first: docs/guide/getting-started.md, Option B.
cargo run -p trusted-server-adapter-axum

# Start local server — Fastly (requires Fastly CLI + Viceroy)
fastly compute serve -C crates/trusted-server-adapter-fastly
```

## Development

```bash
# Format code
cargo fmt

# Lint — use target-matched aliases (workspace has multiple WASM runtimes;
# broad --all-features clippy is not a reliable gate across adapters)
cargo clippy-fastly
cargo clippy-axum
cargo clippy-cloudflare
cargo clippy-spin-native
cargo clippy-spin-wasm

# Run all tests
cargo test-fastly      # Fastly/WASM (requires Viceroy)
cargo test-axum        # Axum native adapter
cargo test-cloudflare  # Cloudflare Workers adapter (native host)
cargo test-spin        # Spin adapter (native host)

# Install the pre-commit URL-host linter hook (once per checkout)
ts dev install-hooks
```

> [!IMPORTANT]
> Every feature pull request needs a spec. When in doubt, write one. See [Features start with a spec](CONTRIBUTING.md#features-start-with-a-spec).

Contributors should run `ts dev install-hooks` to enable the pre-commit
URL-host linter; see [CONTRIBUTING.md](CONTRIBUTING.md) for that and the rest of
the contribution guidelines.

## License

This project is licensed under the Apache License 2.0 - see the [LICENSE](LICENSE) file for details.

**Disclaimer**

THE STANDARDS, THE SPECIFICATIONS, THE MEASUREMENT GUIDELINES, AND ANY OTHER MATERIALS OR SERVICES PROVIDED TO OR USED BY YOU HEREUNDER (THE "PRODUCTS AND SERVICES") ARE PROVIDED "AS IS" AND "AS AVAILABLE," AND IAB TECHNOLOGY LABORATORY, INC. ("TECH LAB") MAKES NO WARRANTY WITH RESPECT TO THE SAME AND HEREBY DISCLAIMS ANY AND ALL EXPRESS, IMPLIED, OR STATUTORY WARRANTIES, INCLUDING, WITHOUT LIMITATION, ANY WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE, AVAILABILITY, ERROR-FREE OR UNINTERRUPTED OPERATION, AND ANY WARRANTIES ARISING FROM A COURSE OF DEALING, COURSE OF PERFORMANCE, OR USAGE OF TRADE. TO THE EXTENT THAT TECH LAB MAY NOT AS A MATTER OF APPLICABLE LAW DISCLAIM ANY IMPLIED WARRANTY, THE SCOPE AND DURATION OF SUCH WARRANTY WILL BE THE MINIMUM PERMITTED UNDER SUCH LAW. THE PRODUCTS AND SERVICES DO NOT CONSTITUTE BUSINESS OR LEGAL ADVICE. TECH LAB DOES NOT WARRANT THAT THE PRODUCTS AND SERVICES PROVIDED TO OR USED BY YOU HEREUNDER SHALL CAUSE YOU AND/OR YOUR PRODUCTS OR SERVICES TO BE IN COMPLIANCE WITH ANY APPLICABLE LAWS, REGULATIONS, OR SELF-REGULATORY FRAMEWORKS, AND YOU ARE SOLELY RESPONSIBLE FOR COMPLIANCE WITH THE SAME, INCLUDING, BUT NOT LIMITED TO, DATA PROTECTION LAWS, SUCH AS THE PERSONAL INFORMATION PROTECTION AND ELECTRONIC DOCUMENTS ACT (CANADA), THE DATA PROTECTION DIRECTIVE (EU), THE E-PRIVACY DIRECTIVE (EU), THE GENERAL DATA PROTECTION REGULATION (EU), AND THE E-PRIVACY REGULATION (EU) AS AND WHEN THEY BECOME EFFECTIVE

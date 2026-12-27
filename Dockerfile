# Runs the market-search MCP server over stdio (used by Glama and other
# registries that start servers in a container). Downloads the v0.6.3 release
# binary and checks it against the pinned SHA-256 before installing it.
FROM debian:bookworm-slim

ARG VERSION=v0.6.3
ARG SHA256=298d908b96b191483c1ac9d74b34fe48d6f6b5763e4f7136c79df285bfc18801

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && curl -fsSL -o /usr/local/bin/market-search \
      "https://github.com/efoltyn/market-search/releases/download/${VERSION}/market-search-x86_64-unknown-linux-gnu" \
 && echo "${SHA256}  /usr/local/bin/market-search" | sha256sum -c - \
 && chmod +x /usr/local/bin/market-search \
 && apt-get purge -y curl && apt-get autoremove -y && rm -rf /var/lib/apt/lists/*

RUN useradd --create-home app
USER app

ENTRYPOINT ["market-search", "mcp"]

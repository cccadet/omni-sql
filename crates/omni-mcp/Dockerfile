# omni-sql MCP server in standalone (introspection-only) mode, for registries
# such as Glama: it answers initialize and tools/list with the same tools,
# schemas and instructions as the app, and every tool call fails with
# "omni-sql desktop is not running". No endpoint, token, credential or
# database is involved. See docs/MCP.md, "Standalone mode".
#
# From the repository root:
#   docker build -f crates/omni-mcp/Dockerfile -t omni-sql-mcp .
#   docker run -i --rm omni-sql-mcp

FROM rust:1.100.1-bookworm AS build
RUN apt-get update \
 && apt-get install --no-install-recommends -y unixodbc-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# DUCKDB_DOWNLOAD_LIB (.cargo/config.toml) links the prebuilt libduckdb.so;
# the binary never calls it, but the dynamic linker still loads it.
RUN cargo build --release --locked -p omni-mcp --bin omni-sql-mcp \
 && mkdir /out \
 && cp target/release/omni-sql-mcp /out/ \
 && find target/release -name 'libduckdb.so' -exec cp {} /out/ \; -quit \
 && test -f /out/libduckdb.so

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install --no-install-recommends -y ca-certificates libssl3 libodbc2 \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --no-create-home omni
COPY --from=build /out/ /opt/omni-sql/
ENV LD_LIBRARY_PATH=/opt/omni-sql \
    OMNI_SQL_MCP_STANDALONE=1
USER omni
ENTRYPOINT ["/opt/omni-sql/omni-sql-mcp"]

# Headless image: the MCP server over stdio (docker run -i), and the CLI with --entrypoint proton-mail-mcp.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p proton-mail-mcp

FROM debian:bookworm-slim
# No ca-certificates: TLS roots are compiled in (webpki-roots), and Bridge's own certificate comes from
# PROTONMAIL_TLS_CA_FILE or PROTONMAIL_TLS_INSECURE_HOSTS.
RUN useradd --create-home --uid 10001 bridge && mkdir /data && chown bridge /data
COPY --from=build /src/target/release/proton-mail-mcp /usr/local/bin/
USER bridge
ENV PROTONMAIL_DATA_DIR=/data
VOLUME /data
ENTRYPOINT ["proton-mail-mcp"]
CMD ["mcp"]

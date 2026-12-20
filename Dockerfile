# Headless image: the MCP server over stdio (docker run -i), and the CLI with --entrypoint proton-mail-mcp.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p proton-mail-mcp && mkdir -p /out/data

# Distroless: glibc and libgcc only, no shell or package manager. It runs as uid 10001, the user earlier images
# created, so existing /data volumes stay writable. The build stage is Debian 12 too, so the binary's glibc matches.
# No CA bundle is needed: TLS roots are compiled in (webpki-roots), and Bridge's own certificate comes from
# PROTONMAIL_TLS_CA_FILE or PROTONMAIL_TLS_INSECURE_HOSTS.
FROM gcr.io/distroless/cc-debian12@sha256:4bed9c8eff0e70bf6547aa04a3b1ea5bba63fb910707b3f94f45556edc2a9238
COPY --from=build /src/target/release/proton-mail-mcp /usr/local/bin/
COPY --from=build --chown=10001:10001 /out/data /data
USER 10001:10001
ENV PROTONMAIL_DATA_DIR=/data
# glibc gives each thread that allocates an arena of its own and keeps freed memory in it: with tokio's worker threads
# the resident set grows far past what is in use. Two arenas keep it near the live heap (ADR-034).
ENV MALLOC_ARENA_MAX=2
VOLUME /data
ENTRYPOINT ["/usr/local/bin/proton-mail-mcp"]
CMD ["mcp"]

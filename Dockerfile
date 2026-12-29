# L'image ne contient que le programme, lié statiquement : ni shell, ni bibliothèque.
FROM docker.io/library/rust:1.101.0-alpine@sha256:70509d3a25850783bcb068ad253beecda2c08c9f9cedfcb7a7afa584d70d96e0 AS construction
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && mkdir /vide && cp target/release/sompitra /sompitra

FROM scratch
COPY --from=construction /sompitra /sompitra
COPY LICENSE /LICENSE
# Un volume neuf prend le propriétaire de ce dossier : le service n'a pas besoin d'être root.
COPY --from=construction --chown=10001:10001 /vide /data
USER 10001:10001
VOLUME /data
EXPOSE 3900
HEALTHCHECK --interval=30s --timeout=6s --start-period=5s --retries=3 CMD ["/sompitra", "health"]
ENTRYPOINT ["/sompitra"]

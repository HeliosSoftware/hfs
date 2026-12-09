# Pinned by digest; Dependabot bumps them.
FROM debian:13.8-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS builder

ARG BINARY_NAME

# Copy staged build context (binary + optional data files)
COPY . /app/

# Fixed binary path, so the exec-form ENTRYPOINT needs no shell
RUN test -n "$BINARY_NAME" || { echo "BINARY_NAME build arg is required"; exit 1; } && \
    mv "/app/$BINARY_NAME" /app/server && \
    chmod 755 /app/server && \
    mkdir /data

FROM gcr.io/distroless/cc-debian13@sha256:2ff50a5ca32d33e00b1889977ea63e1baec14ae20cc6e0d4eb7559cf788934a0

ARG EXPOSE_PORT=8080
# Optional: directory inside the image that `hts run` will auto-import on
# first boot when the target DB is empty. Empty string = no bootstrap. Used
# by the hts image to point at the baked-in terminology-data/ directory.
ARG BOOTSTRAP_DIR=""

WORKDIR /app

COPY --from=builder /app /app
COPY --from=builder --chown=1000:1000 /data /data
VOLUME /data

# Default host binding for all servers (each binary reads only its own env var)
ENV HFS_SERVER_HOST=0.0.0.0
ENV HFS_DATABASE_URL=:memory:
ENV SOF_SERVER_HOST=0.0.0.0
ENV FHIRPATH_SERVER_HOST=0.0.0.0
ENV HTS_SERVER_HOST=0.0.0.0
ENV HTS_BOOTSTRAP_DIR=${BOOTSTRAP_DIR}

# Write state under /data: /app is root-owned (HFS_DATA_DIR stays, it holds shipped search params)
ENV HTS_DATABASE_URL=/data/hts.db
ENV HFS_BULK_EXPORT_OUTPUT_DIR=/data/bulk-export
ENV HFS_BULK_SUBMIT_OUTPUT_DIR=/data/bulk-submit
ENV HFS_EXPORT_DIR=/data/exports

# Numeric, so runAsNonRoot can verify it
USER 1000:1000

EXPOSE ${EXPOSE_PORT}

ENTRYPOINT ["/app/server"]

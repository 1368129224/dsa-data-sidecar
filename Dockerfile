# syntax=docker/dockerfile:1
FROM python:3.11-slim

ENV TZ=Asia/Shanghai \
    PYTHONUTF8=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    PIP_NO_CACHE_DIR=1

# Install minimal runtime packages and configure Asia/Shanghai timezone
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        git \
        ca-certificates \
        curl \
        tzdata \
    && ln -snf "/usr/share/zoneinfo/${TZ}" /etc/localtime \
    && echo "${TZ}" > /etc/timezone \
    && rm -rf /var/lib/apt/lists/*

# Create non-root sidecar user (UID/GID 1000:1000)
RUN groupadd -g 1000 sidecar \
    && useradd -m -u 1000 -g 1000 -s /bin/bash sidecar

WORKDIR /app

# Leverage Docker layer caching for Python dependencies
COPY requirements.txt /app/requirements.txt
RUN pip install --no-cache-dir -r /app/requirements.txt

# Copy application source, scripts, tests, and upstream commit tracker
COPY --chown=sidecar:sidecar data_provider /app/data_provider
COPY --chown=sidecar:sidecar sidecar_api /app/sidecar_api
COPY --chown=sidecar:sidecar scripts /app/scripts
COPY --chown=sidecar:sidecar tests /app/tests
COPY --chown=sidecar:sidecar pytest.ini /app/pytest.ini
COPY --chown=sidecar:sidecar .upstream_commit /app/.upstream_commit

# Ensure writable directories and files exist with proper ownership for non-root user
RUN mkdir -p /app/data_provider /app/.backup /app/logs \
    && touch /app/.upstream_commit \
    && chown -R sidecar:sidecar /app/data_provider /app/.backup /app/logs /app/.upstream_commit \
    && chmod +x /app/scripts/sync_upstream.py /app/scripts/upstream_sync_daemon.py

USER sidecar

EXPOSE 8000

CMD ["uvicorn", "sidecar_api.main:app", "--host", "0.0.0.0", "--port", "8000", "--workers", "1"]

FROM python:3.13-slim-bookworm

LABEL org.opencontainers.image.title="CrabIndex cffetch" \
      org.opencontainers.image.licenses="AGPL-3.0-or-later"

ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
WORKDIR /app
COPY requirements.txt ./
RUN python -m pip install --disable-pip-version-check --no-cache-dir \
    --only-binary=:all: --require-hashes -r requirements.txt

COPY --chown=65532:65532 app.py test_app.py VERSION ./
USER 65532:65532
RUN python -m unittest -v

EXPOSE 8192
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["python", "-c", "import os, urllib.request; urllib.request.urlopen('http://127.0.0.1:' + os.getenv('CFFETCH_PORT', '8192') + '/health', timeout=3)"]
CMD ["python", "app.py"]

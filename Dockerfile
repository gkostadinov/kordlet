FROM python:3.12-slim
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
RUN groupadd --gid 10001 swarmhub && useradd --uid 10001 --gid 10001 --create-home swarmhub
RUN python -m pip install --no-cache-dir webauthn==3.0.1
WORKDIR /app
COPY --chown=10001:10001 swarmhub /app/swarmhub
USER 10001:10001
VOLUME ["/state"]
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s CMD python -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8787/health', timeout=3)"
CMD ["python", "-m", "swarmhub", "controller", "--config", "/state/controller.json"]

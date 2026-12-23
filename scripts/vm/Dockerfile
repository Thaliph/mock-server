# The QEMU runner of scripts/vm-run.sh (#860): it runs one throwaway VM. scripts/vm-run.sh builds it with Podman.
FROM docker.io/library/debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
RUN apt-get update \
    && apt-get install -y --no-install-recommends genisoimage openssh-client qemu-system-x86 qemu-utils \
    && rm -rf /var/lib/apt/lists/*
COPY start.sh /start.sh
CMD ["sh", "/start.sh"]

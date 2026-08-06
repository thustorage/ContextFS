# deltabox-sim runtime image: debian:bookworm-slim + offline criu/python3.
#
# Container egress is restricted on this host, so the .deb closure is
# fetched host-side from deb.debian.org (bookworm main) and installed
# offline. The gate script assembles this build context under
# /mnt/disk/tmp — the debs are never committed to the repo.
#
# criu 4.1.1 (Ubuntu questing; bookworm's 3.17 fails vdso kerndat on
# kernel >= 6.6, and noble dropped the package entirely).
ARG BASE=ubuntu:questing
FROM ${BASE}
COPY debs/ /tmp/debs/
RUN for i in 1 2 3 4 5 6; do \
      dpkg --unpack /tmp/debs/*.deb > /tmp/dpkg.log 2>&1 || true; \
      dpkg --configure -a >> /tmp/dpkg.log 2>&1 || true; \
      missing=0; \
      for f in /tmp/debs/*.deb; do \
        dpkg -s "$(dpkg-deb -f "$f" Package)" 2>/dev/null | grep -q "Status: install ok installed" || missing=1; \
      done; \
      [ "$missing" = 0 ] && break; \
    done; \
    [ "$missing" = 0 ] || { tail -50 /tmp/dpkg.log; exit 1; }; \
    rm -rf /tmp/debs && criu --version && python3 --version
COPY py/ /opt/deltabox-sim/
WORKDIR /opt/deltabox-sim
ENTRYPOINT ["python3", "gate.py"]

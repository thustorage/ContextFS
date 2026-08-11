# syntax=docker/dockerfile:1
# agentstate-criu:questing — replay image for the container arms
# (git-criu / branchfs-criu / deltabox-sim) of the gate14 agent-state
# matrix (benchmarks/agent-state/matrix.json).
#
# Reproducible rebuild of the hand-assembled 2026-08-07 image (recipe
# recovered via `docker history`; archaeology in README.md), closing the
# v5 failure-class-A tool gap: 58 matrix cells failed rc-validation with
# (arm_rc=127, null_rc=6|0) first mismatches — "command not found" in
# this image while the full SWE-bench eval image had the tool.
#
# Build (the host's docker bridge has no egress; apt needs --network=host):
#   docker build --network=host -t agentstate-criu:questing \
#     benchmarks/agent-state/criu-image
#
# python3.10 is transplanted from the sphinx eval image (every full
# swebench eval image ships the same ubuntu-22.04-era 3.10.12); override
# PY310_SRC to use another instance's image.
ARG PY310_SRC=swebench/sweb.eval.x86_64.sphinx-doc_1776_sphinx-9229:latest
FROM ${PY310_SRC} AS py310src

FROM ubuntu:questing

# --- base stack, identical to the 2026-08-07 image ---------------------
# criu pinned: the baseline's claims are about stock CRIU 4.1.1 (the
# original installed the same 4.1.1-1build1 from an offline deb closure,
# only because the build host's container bridge had no egress).
# python3 (3.13.x) drives replay_driver.py; git is the git-criu arm's fs
# state tool; libfuse3-4+fuse3 serve branchfs-criu's vendored FUSE daemon.
RUN export DEBIAN_FRONTEND=noninteractive \
 && apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends \
      criu=4.1.1-1build1 \
      python3 \
      git \
      libfuse3-4 \
      fuse3 \
 && rm -rf /var/lib/apt/lists/*

# --- v5 class-A gap (evidence per step in README.md) --------------------
# curl + ca-certificates: the (127,6) class — 25 trajectory steps gate
#   their rc on curl (django 18, matplotlib 5, sympy 2).
# texlive + ghostscript: the (1,0) class — matplotlib orig=129 renders
#   usetex text via subprocess('latex'); the full matplotlib image ships
#   texlive (incl. -latex-extra for type1cm.sty and cm-super-minimal for
#   type1ec.sty, both in matplotlib's default usetex preamble) and
#   ghostscript. dvipng is deliberately NOT installed: the full image
#   lacks it too (verified 2026-08-10), so installing it would diverge
#   from the null reference, not converge.
# wget/patch/jq/file/make/gcc: present in all six full eval images,
#   unused by the frozen trajectories today (rc-neutral fidelity).
RUN export DEBIAN_FRONTEND=noninteractive \
 && apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends \
      ca-certificates \
      curl \
      texlive-latex-recommended \
      texlive-latex-extra \
      texlive-fonts-recommended \
      cm-super-minimal \
      ghostscript \
      wget \
      patch \
      jq \
      file \
      make \
      gcc \
 && rm -rf /var/lib/apt/lists/*

# --- conda on PATH: the (127,0) class -----------------------------------
# Every full eval image sets ENV PATH=/opt/miniconda3/bin:...; steps
# ending in `conda env list` (sympy orig=93, sphinx orig=43) 127'd here.
# The dir only exists at container runtime (bind-mounted rootfs); a PATH
# entry for a missing dir is simply skipped by execvp.
ENV PATH=/opt/miniconda3/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ENV TZ=Etc/UTC

# --- /usr/bin/python3.10: the other (127,0) class ------------------------
# sphinx orig=45 invokes /usr/bin/python3.10 by absolute path. questing
# ships only python 3.13, so transplant the 22.04-era 3.10.12 from the
# full eval image (verified to run on questing's glibc 2.42 stack).
COPY --from=py310src /usr/bin/python3.10 /usr/bin/python3.10
COPY --from=py310src /usr/lib/python3.10 /usr/lib/python3.10
COPY --from=py310src /usr/lib/x86_64-linux-gnu/libpython3.10.so.1.0 \
     /usr/lib/x86_64-linux-gnu/libpython3.10.so.1.0
RUN ldconfig

# The 2026-08-07 image's effective entrypoint (a docker-commit artifact
# of its manual assembly). The matrix adapters always override it
# (--entrypoint sleep); this only affects manual inspection runs.
ENTRYPOINT ["sh"]

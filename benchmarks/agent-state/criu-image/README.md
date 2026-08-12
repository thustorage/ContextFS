# criu-image — `agentstate-criu:questing`

Replay image for the gate14 agent-state matrix's container arms
(`git-criu`, `branchfs-criu`, `deltabox-sim`; the adapters reference this
exact tag — `adapters_git.py:CRIU_IMAGE`). The arms bind-mount the
per-instance SWE-bench rootfs (`/testbed`, `/opt/miniconda3`) into this
minimal image, so any tool the frozen trajectories need from the *base
userland* must live in this image. The determinism reference (`null`
arm) runs the full `swebench/sweb.eval.x86_64.*` image per instance.

## Build

```sh
# the host's docker bridge has no egress; apt needs host networking
docker build --network=host -t agentstate-criu:questing \
  benchmarks/agent-state/criu-image
```

Requires `swebench/sweb.eval.x86_64.sphinx-doc_1776_sphinx-9229:latest`
locally (python3.10 transplant source; override with
`--build-arg PY310_SRC=<any full eval image>`).

## Base recipe (reconstructed)

The 2026-08-07 image was assembled by hand, not from a Dockerfile.
Recovered via `docker history --no-trunc` + `docker image inspect`:

- base `ubuntu:questing` (25.10, `sha256:7cc5e35f6567…`, 2026-06-10)
- layered on the `deltabox-sim:questing` build
  (`baselines/deltabox-sim/Dockerfile`): an offline deb closure
  (`COPY debs/ /tmp/debs` + `dpkg --unpack` loop) providing
  **criu 4.1.1-1build1**, libcompel1, and **python3 3.13.7**
  (3.13.7-1ubuntu0.4) — the closure survives at
  `/mnt/disk/tmp/dbsim-build/debs/`. The deb route existed only because
  the build host's container bridge has no egress; questing/universe
  still serves exactly `criu 4.1.1-1build1`, so the rebuild installs
  from apt with a version pin.
- two `docker commit`-style layers adding `git` and `libfuse3-4`+`fuse3`
- final config `Entrypoint ["sh"]`, `WorkingDir /opt/deltabox-sim`
  (commit artifacts; the adapters always run `--entrypoint sleep`)

Dropped in the rebuild, as no criu-arm adapter references them:
`/opt/deltabox-sim/*.py` (gate13 uses the separate
`deltabox-sim:questing` image, untouched) and the old WORKDIR.

## Why each tool group was added — v5 failure class A

The 2026-08-09/10 full-matrix runs (run1/run2) failed 58 cells on
rc-validation mismatches shaped (arm_rc=127, null_rc=6) ×42 and
(127,0) ×16 — `127` = command not found in this minimal image while the
full eval image had the tool (v5 census — pre-condensation revision `0889a1f` of `baselines-config.md` §8b, class A).

The raw run1/run2 cell trees were deleted (2026-08-10), so the per-step
evidence was regenerated deterministically: each instance's frozen
linear trajectory (`benchmarks/trajectory-gen/frozen/*.steps.jsonl`)
was replayed inside the old image with the criu arms' exact mounts/env
(`--network none`, rootfs binds, conda-env PATH prefix, mirror), and
first-pass rcs were diffed against the surviving null-arm reference
(`benchmarks/agent-state/out/<iid>.null.linear`). The resulting
per-instance mismatch counts match the deleted runs' gate14-assert
counts **exactly** (linear: django 18, matplotlib 6, sympy 3, sphinx 2,
pylint 0, pytest 0).

| gap | evidence (orig steps, arm_rc vs null_rc) | fix |
|---|---|---|
| `curl` | django orig 17,19,22,24,26,83,85,91,97,101,103,117,119,127,129,131,135,139; matplotlib orig 28,53,59,90,91; sympy orig 75,77 — all (127,6): `curl … && …` gates the step rc; the null arm's curl runs and fails with 6 (can't resolve — replay is network-off) | apt `curl` + `ca-certificates` |
| conda on PATH | sympy orig 93, sphinx orig 43 — (127,0): both end in `conda env list`; every full image sets `ENV PATH=/opt/miniconda3/bin:…`, this image didn't | `ENV PATH=/opt/miniconda3/bin:…` |
| `/usr/bin/python3.10` | sphinx orig 45 — (127,0): invoked by absolute path; all full images ship 3.10.12 (22.04-era base), questing only has 3.13 | multi-stage `COPY --from` the full eval image (verified running on questing) |
| TeX toolchain (`latex`, `gs`) | matplotlib orig 129 — (1,0): usetex render shells out to `latex` (`FileNotFoundError: 'latex'` in the old image) | apt `texlive-latex-recommended` `texlive-latex-extra` `texlive-fonts-recommended` `cm-super-minimal` `ghostscript` (type1cm.sty / type1ec.sty live in -extra / cm-super-minimal — matplotlib's default usetex preamble needs both) |
| `wget` `patch` `jq` `file` `make` `gcc` | present in all six full images; unused by the frozen trajectories (rc-neutral fidelity, class stays closed) | apt |

### Deliberately NOT installed (would *create* mismatches vs the null reference)

- `unzip` — pylint orig 15 / sphinx orig 65 / sympy orig 25 have
  null_rc=127 (absent from those full images too; only matplotlib's
  image ships it, and matplotlib's trajectory never calls it).
- `ripgrep` (`rg`) — matplotlib orig 4/5 have null_rc=127; sympy
  orig 5 pipes `rg | head` (rc masked either way).
- `dvipng` — absent even from the full matplotlib image (verified:
  `find / -name 'dvipng*'` empty; the usetex render path needs only
  `latex`+`gs`). Installing it would make the criu arms *more* capable
  than the null reference.

### Residual, accepted divergences

- `/usr/bin/python3` is 3.13 here vs 3.10 in the full images, and
  unversioned `/usr/bin/python` is absent here — no frozen step invokes
  either by absolute path (verified across all six trajectories).
- questing texlive is 2024-era vs the full image's 2021 — rendering
  metrics may differ in text output; all usetex test steps are
  pipe-masked (`| tail`), so step rcs are unaffected.
- The sympy orig 119/159 (0,1) pairs seen in the evidence replay are
  mirror drift (a `pytest<5` wheel was added to
  `benchmarks/agent-state/mirror` after the null references were
  recorded), not a tool gap.

## Verify

```sh
docker run --rm --entrypoint sh agentstate-criu:questing -c \
  'criu --version && python3 --version && /usr/bin/python3.10 --version && for t in curl wget patch jq file make gcc latex pdflatex gs; do command -v $t; done'
docker run --rm --privileged --entrypoint sh agentstate-criu:questing -c 'criu check --shell-job'
# conda resolves only with an instance rootfs bind-mounted (as the arms do):
docker run --rm --entrypoint sh -v /mnt/disk/agentstate/rootfs/sympy__sympy-16597/opt/miniconda3:/opt/miniconda3 \
  agentstate-criu:questing -c 'command -v conda && conda --version'
```

The previous hand-built image is preserved as
`agentstate-criu:questing-prev5`.

## Verification of the 2026-08-10 rebuild

- `criu --version` → 4.1.1; `python3` → 3.13.7; `/usr/bin/python3.10` →
  3.10.12; all added tools resolve; `dvipng`/`unzip`/`rg` stay absent.
- `docker run --rm --privileged … criu check --shell-job` → "Looks
  good", rc 0 (one harmless warning: "Can't keep kdat cache on
  non-tempfs").
- The matplotlib orig=129 usetex render returns rc 0 with a
  byte-identical bounding width (53.041784598716184) to the full eval
  image.
- Full deterministic replay of all six frozen linear trajectories in the
  new image vs the null reference: 0 mismatches everywhere, except sympy
  orig 119/159 (0,1) — mirror drift, see above. Old image baseline for
  the same replay: django 18, matplotlib 6, sympy 3 (+2 mirror-drift),
  sphinx 2, pylint 0, pytest 0.
- One real harness cell end-to-end (`git-criu`, pytest-dev, linear,
  5 checkpoint verbs with actual criu dumps): rc_validation 0
  unexpected / 0 accepted; wall 54.6 s, in line with the matrix's ~55 s.
